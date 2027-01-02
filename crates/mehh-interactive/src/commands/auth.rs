use super::*;

#[cfg(test)]
pub(crate) fn oauth_login_http_client() -> anyhow::Result<reqwest::Client> {
    mehh_ai::http_safety::build_safe_http_client(
        mehh_ai::http_safety::DnsPolicy::PublicOnly,
        Duration::from_secs(30),
        Some(Duration::from_secs(30)),
    )
}

/// Logs into a provider and stores the resulting credential, delivering any interactive
/// OAuth URL through `on_prompt` instead of writing directly to stdout.
pub async fn perform_login_with_prompt<F>(
    provider: &str,
    api_key: Option<&str>,
    auth_file: Option<&Path>,
    on_prompt: F,
) -> anyhow::Result<String>
where
    F: FnOnce(String) + Send,
{
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        let cred = StoredCredential::ApiKey {
            key: Some(key.to_string()),
            env: None,
        };
        mehh_coding_agent::auth::save_credential_async(provider, &cred, auth_file).await?;
        return Ok(format!("Saved API key for {provider}"));
    }

    let kind = mehh_coding_agent::auth::oauth_kind_for_provider(provider).ok_or_else(|| {
        anyhow::anyhow!("Provider '{provider}' does not support OAuth. Provide an API key instead.")
    })?;

    let cred = match kind {
        OAuthProviderKind::Anthropic | OAuthProviderKind::OpenAiChatGpt => {
            login_via_pkce_with_prompt(kind, on_prompt).await?
        }
    };

    mehh_coding_agent::auth::save_credential_async(provider, &cred, auth_file).await?;
    Ok(format!("Logged in to {provider}"))
}

/// Logs into a provider and stores the resulting credential without writing to stdout.
///
/// An explicit API key is stored verbatim; otherwise the provider's OAuth PKCE flow is used.
/// CLI callers that want OAuth URLs printed to stdout should use [`perform_login_with_prompt`].
pub async fn perform_login(
    provider: &str,
    api_key: Option<&str>,
    auth_file: Option<&Path>,
) -> anyhow::Result<String> {
    perform_login_with_prompt(provider, api_key, auth_file, |_| {}).await
}

/// Removes the stored credential for a provider. Returns true when one was removed.
pub fn perform_logout(provider: &str, auth_file: Option<&Path>) -> anyhow::Result<bool> {
    mehh_coding_agent::auth::remove_credential(provider, auth_file)
}

/// Refreshes the session API key after a login so the running agent uses the new
/// credential without a restart.
///
/// Only the credential of the session's own provider can replace the session key:
/// a key stored for another provider would be sent to the wrong endpoint.
pub async fn refresh_session_api_key(
    session: &mut AgentSession,
    provider: &str,
    auth_file: Option<&Path>,
) -> anyhow::Result<()> {
    // Invalidate subagent key caches unconditionally so logging in to a
    // secondary/worker/subagent provider drops stale credentials too.
    session.clear_subagent_api_key_cache();

    let matches_lead = provider.eq_ignore_ascii_case(&session.model.provider);
    let matches_worker = mehh_ai::lock_recover(&session.lead_worker)
        .worker_model()
        .is_some_and(|w| provider.eq_ignore_ascii_case(&w.provider));
    let matches_aux = session
        .auxiliary_target()
        .is_some_and(|a| provider.eq_ignore_ascii_case(&a.model.provider));
    if !matches_lead && !matches_worker && !matches_aux {
        return Ok(());
    }

    // The credential that was just stored wins over ambient environment variables.
    use mehh_ai::oauth::CredentialStore;
    let resolved_path = match auth_file {
        Some(p) => p.to_path_buf(),
        None => mehh_coding_agent::auth::default_auth_path()?,
    };
    let cred = mehh_coding_agent::auth::FileCredentialStore::for_path(resolved_path)
        .read(provider)
        .await?;
    let key = cred.as_ref().and_then(|c| {
        mehh_coding_agent::auth::extract_credential_api_key(c, provider, mehh_ai::now_ms())
    });

    if let Some(key) = key {
        if matches_lead {
            session.set_api_key(Some(key.clone()));
        } else {
            if matches_worker {
                session.set_worker_api_key_for_provider(provider, Some(key.clone()));
            }
            if matches_aux {
                session.set_auxiliary_api_key_for_provider(provider, Some(key));
            }
        }
    }
    Ok(())
}

/// Runs the OAuth PKCE flow against a loopback callback listener.
pub(super) async fn login_via_pkce_with_prompt<F>(
    kind: OAuthProviderKind,
    on_prompt: F,
) -> anyhow::Result<StoredCredential>
where
    F: FnOnce(String),
{
    // Keep the listener bound until the callback helper takes ownership;
    // dropping it here would let another process steal the port (TOCTOU).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("Failed to bind loopback listener for OAuth callback")?;
    let port = listener
        .local_addr()
        .context("Failed to read loopback listener address")?
        .port();

    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let pkce = oauth::generate_pkce();
    let state = uuid::Uuid::new_v4().to_string();
    let url = oauth::build_authorize_url(kind, &pkce.challenge, &state, &redirect_uri)?;

    on_prompt(format!("Open the following URL to authenticate:\n{url}"));

    let code =
        oauth::wait_for_loopback_callback(listener, &state, Duration::from_secs(300)).await?;
    oauth::exchange_code_for_tokens_with_state(
        kind,
        &code,
        &pkce.verifier,
        &redirect_uri,
        Some(&state),
    )
    .await
}

/// Loads `ModelRegistry` from explicit optional paths, surfacing non-fatal warnings.
pub(crate) fn load_interactive_registry_from_paths(
    models_file: Option<&std::path::Path>,
    discovered_models_file: Option<&std::path::Path>,
) -> (mehh_coding_agent::models_config::ModelRegistry, Option<String>) {
    match mehh_coding_agent::models_config::ModelRegistry::load_with_discovered_or_default(
        models_file,
        discovered_models_file,
    ) {
        Ok((reg, Some(disc_err))) => (
            reg,
            Some(format!(
                "Discovered models cache could not be read: {disc_err}"
            )),
        ),
        Ok((reg, None)) => (reg, None),
        Err(base_err) => (
            mehh_coding_agent::models_config::ModelRegistry::builtin_only(),
            Some(format!("Failed to load models registry: {base_err}")),
        ),
    }
}

/// Loads `ModelRegistry` with optional discovered-models cache, surfacing non-fatal warnings.
pub(crate) fn load_interactive_registry(
    state: &InteractiveState,
) -> (mehh_coding_agent::models_config::ModelRegistry, Option<String>) {
    load_interactive_registry_from_paths(
        state.models_file.as_deref(),
        state.discovered_models_file.as_deref(),
    )
}

/// Computes connected providers from disk/env/config plus any active session credential.
pub(crate) fn connected_providers_with_session(
    session: &AgentSession,
    state: &InteractiveState,
    reg: &mehh_coding_agent::models_config::ModelRegistry,
) -> (Vec<mehh_coding_agent::auth::ConnectedProvider>, Option<String>) {
    let mut warn = None;
    let mut connected = match mehh_coding_agent::auth::list_connected_providers(state.auth_file.as_deref(), reg) {
        Ok(list) => list,
        Err(e) => {
            warn = Some(format!("Failed to read stored credentials: {e}"));
            Vec::new()
        }
    };

    let active_provider = session.model.provider.trim().to_ascii_lowercase();
    let has_active_key = session
        .api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    if (active_provider == "faux" || has_active_key)
        && !active_provider.is_empty()
        && !connected
            .iter()
            .any(|p| p.provider_id.eq_ignore_ascii_case(&active_provider))
    {
        connected.push(mehh_coding_agent::auth::ConnectedProvider {
            provider_id: active_provider,
            source: mehh_coding_agent::auth::CredentialSource::AuthFile,
            has_oauth: false,
        });
    }

    (connected, warn)
}

/// Refreshes `state.connected_provider_count` from auth/env/models configuration.
pub(crate) fn refresh_connected_state(session: &AgentSession, state: &mut InteractiveState) {
    state.invalidate_autocomplete_caches();
    let (reg, _warn) = load_interactive_registry(state);
    state.set_cached_custom_providers_from_registry(&reg);
    let (connected, _auth_warn) = connected_providers_with_session(session, state, &reg);
    state.connected_provider_count = connected
        .iter()
        .filter(|p| !p.provider_id.eq_ignore_ascii_case("faux"))
        .count();
}

pub(crate) fn open_connect_provider_selector_with(
    session: &AgentSession,
    state: &mut InteractiveState,
    reg: &mehh_coding_agent::models_config::ModelRegistry,
    connected: &[mehh_coding_agent::auth::ConnectedProvider],
    auth_err: Option<String>,
) {
    if let Some(err) = auth_err {
        state.push_item(TranscriptItem::System(err));
    }

    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut selected_idx = 0usize;

    for spec in mehh_ai::KNOWN_PROVIDERS {
        let lower_id = spec.id.to_ascii_lowercase();
        seen.insert(lower_id.clone());
        let conn = connected
            .iter()
            .find(|c| c.provider_id.eq_ignore_ascii_case(spec.id));
        let auth_methods = if spec
            .auth_methods
            .contains(&mehh_ai::ProviderAuthMethod::OAuth)
            && spec
                .auth_methods
                .contains(&mehh_ai::ProviderAuthMethod::ApiKey)
        {
            "OAuth · API key"
        } else if spec
            .auth_methods
            .contains(&mehh_ai::ProviderAuthMethod::OAuth)
        {
            "OAuth"
        } else {
            "API key"
        };

        let is_active_provider = session.model.provider.eq_ignore_ascii_case(spec.id);
        let (label, desc) = if let Some(c) = conn {
            let src = if c.has_oauth {
                "OAuth"
            } else {
                auth_methods
            };
            (
                format!("{} ✓ connected", spec.display_name),
                format!("{} · {} · connected", spec.id, src),
            )
        } else {
            (
                spec.display_name.to_string(),
                format!("{} · {}", spec.id, auth_methods),
            )
        };
        let mut item = SelectItem::new(spec.id, label).with_description(desc);
        if conn.is_some() {
            item = item.with_label_color(state.theme.success.clone());
        }
        if is_active_provider && conn.is_some() {
            selected_idx = items.len();
        }
        items.push(item);
    }

    let mut custom_ids: Vec<String> = reg
        .provider_configs()
        .keys()
        .filter(|k| !seen.contains(&k.trim().to_ascii_lowercase()))
        .cloned()
        .collect();
    custom_ids.sort();
    for id in custom_ids {
        let base_desc = reg
            .provider_config(&id)
            .and_then(|c| c.base_url.as_deref())
            .unwrap_or("custom endpoint");
        let is_conn = connected
            .iter()
            .any(|c| c.provider_id.eq_ignore_ascii_case(&id));
        let label = if is_conn {
            format!("{id} ✓ connected")
        } else {
            id.clone()
        };
        let mut item =
            SelectItem::new(id.clone(), label).with_description(format!("Custom · {base_desc}"));
        if is_conn {
            item = item.with_label_color(state.theme.success.clone());
        }
        items.push(item);
    }

    items.push(
        SelectItem::new(
            "__custom__",
            "+ Custom OpenAI-compatible (Ollama / vLLM / Proxy)",
        )
        .with_description("Configure custom base URL and optional API key")
        .with_label_color(state.theme.accent.clone()),
    );

    state.open_modal(Selector {
        kind: SelectorKind::Login,
        list: select_list_preselected(items, 10, selected_idx),
        settings_list: None,
    });
}

/// Opens the unified `/connect` provider selector modal.
pub(crate) fn open_connect_provider_selector(
    session: &AgentSession,
    state: &mut InteractiveState,
) {
    let (reg, _warn) = load_interactive_registry(state);
    state.set_cached_custom_providers_from_registry(&reg);
    let (connected, auth_err) = connected_providers_with_session(session, state, &reg);
    open_connect_provider_selector_with(session, state, &reg, &connected, auth_err);
}

/// Opens the appropriate `/connect` flow directly for `provider` (`__custom__`, OAuth/connected methods, or API key input).
pub(crate) fn open_connect_for_provider(
    provider: &str,
    session: &AgentSession,
    state: &mut InteractiveState,
) {
    if state.has_tool_approval() {
        return;
    }
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        open_connect_provider_selector(session, state);
        return;
    }
    if trimmed.eq_ignore_ascii_case("__custom__") {
        state.connect_input = Some(crate::ConnectInputState {
            kind: crate::ConnectInputKind::CustomProviderId,
            value: String::new(),
            masked: false,
            error: None,
        });
        state.open_modal(Selector {
            kind: SelectorKind::ConnectInput,
            list: SelectList::new(Vec::new(), 1),
            settings_list: None,
        });
        return;
    }

    let prov_id = trimmed.to_ascii_lowercase();
    let supports_oauth = mehh_coding_agent::auth::oauth_kind_for_provider(&prov_id).is_some();
    let (reg, warn) = load_interactive_registry(state);
    state.set_cached_custom_providers_from_registry(&reg);
    if let Some(w) = warn {
        state.push_item(TranscriptItem::System(w));
    }
    let (connected, auth_err) = connected_providers_with_session(session, state, &reg);
    if let Some(err) = auth_err {
        state.push_item(TranscriptItem::System(err));
    }
    let is_connected = connected
        .iter()
        .any(|c| c.provider_id.eq_ignore_ascii_case(&prov_id));

    if supports_oauth || is_connected {
        let mut methods = Vec::new();
        if supports_oauth {
            methods.push(
                SelectItem::new("oauth", "OAuth Login")
                    .with_description("Sign in via browser or device code"),
            );
        }
        methods.push(
            SelectItem::new("api_key", "Paste API Key")
                .with_description("Store an API key in ~/.mehh/agent/auth.json"),
        );
        if is_connected {
            methods.push(
                SelectItem::new("refresh_models", "↻ Refresh Models")
                    .with_description("Fetch live models for this provider"),
            );
            methods.push(
                SelectItem::new("disconnect", "Disconnect Provider")
                    .with_description("Remove stored credential and cached models")
                    .with_label_color(state.theme.error.clone()),
            );
        }
        state.connect_provider_target = Some(prov_id);
        state.open_modal(Selector {
            kind: SelectorKind::ConnectMethod,
            list: SelectList::new(methods, 6).with_theme(state.theme.clone()),
            settings_list: None,
        });
    } else {
        let display = mehh_ai::find_provider_spec(&prov_id)
            .map(|s| s.display_name.to_string())
            .unwrap_or_else(|| prov_id.clone());
        state.connect_input = Some(crate::ConnectInputState {
            kind: crate::ConnectInputKind::ApiKey {
                provider: prov_id,
                display_name: display,
            },
            value: String::new(),
            masked: true,
            error: None,
        });
        state.open_modal(Selector {
            kind: SelectorKind::ConnectInput,
            list: SelectList::new(Vec::new(), 1),
            settings_list: None,
        });
    }
}

/// Disconnects a provider uniformly across `auth.json`, custom `models.json`, `discovered-models.json`, and active session key.
pub(crate) async fn disconnect_provider(
    provider: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    let target = provider.trim().to_ascii_lowercase();
    if target.is_empty() {
        return;
    }

    state.cancel_active_discovery();

    let cred_removed = match mehh_coding_agent::auth::remove_credential_async(&target, state.auth_file.as_deref())
        .await
    {
        Ok(removed) => removed,
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "Failed to disconnect {target}: {e}"
            )));
            return;
        }
    };

    let custom_removed = match mehh_coding_agent::models_config::disconnect_provider_in_models_file_async(
        &target,
        state.models_file.as_deref(),
    )
    .await
    {
        Ok(removed) => removed,
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "Warning: failed to update models config while disconnecting {target}: {e}"
            )));
            false
        }
    };

    if let Err(e) = mehh_coding_agent::models_config::remove_discovered_provider_models_async(
        &target,
        state.discovered_models_file.as_deref(),
    )
    .await
    {
        state.push_item(TranscriptItem::System(format!(
            "Warning: could not clear cached models for {target}: {e}"
        )));
    }

    let cleared_session_key = session.clear_provider_api_keys(&target);

    refresh_connected_state(session, state);
    state.push_item(TranscriptItem::System(
        if cred_removed || custom_removed {
            format!("Disconnected {target}.")
        } else if cleared_session_key {
            format!("Cleared active session key for {target}.")
        } else {
            format!("No stored credential or custom endpoint for {target}.")
        },
    ));
}

/// Opens `/model` listing ONLY models from connected providers, or redirects to `/connect` when none are connected.
pub(crate) fn open_model_selector(session: &AgentSession, state: &mut InteractiveState) {
    let (reg, warn) = load_interactive_registry(state);
    state.set_cached_custom_providers_from_registry(&reg);
    if let Some(w) = warn {
        state.push_item(TranscriptItem::System(w));
    }
    let (connected, auth_err) = connected_providers_with_session(session, state, &reg);
    if let Some(err) = auth_err {
        state.push_item(TranscriptItem::System(err));
    }

    if connected.is_empty() {
        state.push_item(TranscriptItem::System(
            "No provider connected yet. Connect a provider to load its models.".to_string(),
        ));
        open_connect_provider_selector_with(session, state, &reg, &connected, None);
        return;
    }

    let models = reg.models_for_connected_providers(&connected);
    if models.is_empty() {
        state.push_item(TranscriptItem::System(
            "No models available yet. Connect a provider or refresh models.".to_string(),
        ));
        open_connect_provider_selector_with(session, state, &reg, &connected, None);
        return;
    }

    let mut items: Vec<SelectItem> = Vec::with_capacity(models.len() + 2);
    let mut selected_idx = 0usize;
    for m in &models {
        let is_current = m.provider.eq_ignore_ascii_case(&session.model.provider)
            && m.id.eq_ignore_ascii_case(&session.model.id);
        if is_current {
            selected_idx = items.len();
        }
        let ctx_k = m.context_window / 1000;
        let prof = mehh_ai::model_thinking_profile(m);
        let mut desc = if m.reasoning {
            if ctx_k > 0 {
                format!(
                    "{} · {}k ctx · thinking ({})",
                    m.id,
                    ctx_k,
                    thinking_level_label(prof.default_level)
                )
            } else {
                format!(
                    "{} · thinking ({})",
                    m.id,
                    thinking_level_label(prof.default_level)
                )
            }
        } else if ctx_k > 0 {
            format!("{} · {}k ctx", m.id, ctx_k)
        } else {
            m.id.clone()
        };
        if is_current {
            desc.push_str(" (current)");
        }
        let label = if is_current {
            format!("{} ({}) (current)", m.name, m.provider)
        } else {
            format!("{} ({})", m.name, m.provider)
        };
        let mut item =
            SelectItem::new(format!("{}/{}", m.provider, m.id), label).with_description(desc);
        if is_current {
            item = item.with_label_color(state.theme.accent.clone());
        }
        items.push(item);
    }

    items.push(
        SelectItem::new(
            "__action:refresh_models",
            "↻ Refresh models from connected providers",
        )
        .with_description("Fetch latest models from provider APIs")
        .with_label_color(state.theme.accent.clone()),
    );
    items.push(
        SelectItem::new("__action:connect_provider", "+ Connect another provider...")
            .with_description("Add OAuth, API key, or custom endpoint")
            .with_label_color(state.theme.accent.clone()),
    );

    state.open_modal(Selector {
        kind: SelectorKind::Model,
        list: select_list_preselected(items, 10, selected_idx),
        settings_list: None,
    });
}

/// Switches the session's model using an already-resolved [`mehh_ai::Model`] and registry.
pub(crate) async fn apply_interactive_resolved_model(
    m: mehh_ai::Model,
    reg: &mehh_coding_agent::models_config::ModelRegistry,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    let resolved_key = if m.provider != "faux" && m.api != "faux" {
        match mehh_coding_agent::auth::resolve_api_key_async(&m.provider, None, state.auth_file.as_deref())
            .await
        {
            Ok(key) => key.or_else(|| reg.provider_api_key(&m.provider).map(str::to_string)),
            Err(e) => {
                state.push_item(TranscriptItem::System(format!(
                    "Failed to resolve credentials for '{}': {e}",
                    m.provider
                )));
                return;
            }
        }
    } else {
        None
    };

    let prev_provider = session.model.provider.clone();
    let prev_model_id = session.model.id.clone();
    let provider_changed = !session.model.provider.eq_ignore_ascii_case(&m.provider);
    let prov = AgentSession::default_provider_for_model(&m);
    session.set_model(m.clone(), prov);
    if provider_changed || !session.has_explicit_api_key() {
        session.set_api_key(resolved_key);
    }
    session.sync_thinking_for_model(true);
    session.record_model_change(&prev_provider, &prev_model_id);
    state.invalidate_autocomplete_caches();
    refresh_connected_state(session, state);

    if !m.provider.eq_ignore_ascii_case("faux") {
        session.settings.default_provider = Some(m.provider.clone());
        session.settings.default_model = Some(m.id.clone());
        if let Err(e) = persist_settings_keys_async(
            session.settings.clone(),
            vec![
                "default_provider".to_string(),
                "default_model".to_string(),
            ],
            state.settings_file.clone(),
        )
        .await
        {
            state.push_item(TranscriptItem::System(format!(
                "Warning: could not persist default provider/model: {e}"
            )));
        }
    }

    let profile = mehh_ai::model_thinking_profile(&session.model);
    let thinking_note = if profile.supported {
        format!(
            "thinking: {}",
            thinking_level_label(session.thinking_level().unwrap_or(ThinkingLevel::Off))
        )
    } else {
        "thinking: n/a".to_string()
    };
    state.push_item(TranscriptItem::System(format!(
        "Switched model to {} ({}) · {thinking_note}",
        m.name, m.provider
    )));
}

/// Switches the session's model via [`ModelRegistry`] and asynchronously refreshes credentials.
pub(crate) async fn apply_interactive_model_switch(
    target: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    let (reg, warn) = load_interactive_registry(state);
    if let Some(w) = warn {
        state.push_item(TranscriptItem::System(w));
    }
    let resolved = reg.resolve_or_infer_known_family(target, None).or_else(|| {
        reg.models()
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(target.trim()))
            .cloned()
    });
    let Some(m) = resolved else {
        let model_ids: Vec<&str> = reg.models().iter().map(|m| m.id.as_str()).collect();
        let hint = mehh_tui::suggest_closest(target.trim(), &model_ids)
            .map(|best| format!(" Did you mean '{best}'?"))
            .unwrap_or_default();
        state.push_item(TranscriptItem::System(format!(
            "Unknown model: '{target}'.{hint}"
        )));
        return;
    };

    apply_interactive_resolved_model(m, &reg, session, state).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScopedEnvVar {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, val: &str, _lock: &tokio::sync::MutexGuard<'_, ()>) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: Caller holds `crate::ENV_MUTEX`.
            unsafe {
                std::env::set_var(key, val);
            }
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            // SAFETY: Guard stays within `crate::ENV_MUTEX` scope.
            unsafe {
                match self.prev.take() {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[tokio::test]
    async fn refresh_session_api_key_checks_oauth_expiry_and_env_fallback() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("refresh_auth_checks");
        let auth_file = dir.path().join("auth.json");

        let mut model = mehh_ai::faux_model();
        model.provider = "openai".to_string();
        model.api = "openai-responses".to_string();
        let mut session = AgentSession::new_with_trust(
            dir.path().to_path_buf(),
            model,
            Arc::new(mehh_ai::FauxProvider::new()),
            mehh_coding_agent::SessionManager::in_memory(dir.path()),
            mehh_coding_agent::Settings::default(),
            true,
        );

        // 1. Expired OAuth token must NOT populate stale access token
        mehh_coding_agent::auth::save_credential_async(
            "openai",
            &StoredCredential::OAuth {
                access: "stale-expired-access".to_string(),
                refresh: "rt".to_string(),
                expires: 1,
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .await
        .unwrap();
        refresh_session_api_key(&mut session, "openai", Some(&auth_file))
            .await
            .unwrap();
        assert_eq!(
            session.api_key, None,
            "expired OAuth token must yield None rather than stale access"
        );

        // 2. StoredCredential::ApiKey { env: Some(...) } resolves via env map fallback
        let mut env_map = std::collections::HashMap::new();
        env_map.insert("OPENAI_API_KEY".to_string(), "sk-from-cred-env".to_string());
        mehh_coding_agent::auth::save_credential_async(
            "openai",
            &StoredCredential::ApiKey {
                key: None,
                env: Some(env_map),
            },
            Some(&auth_file),
        )
        .await
        .unwrap();
        refresh_session_api_key(&mut session, "openai", Some(&auth_file))
            .await
            .unwrap();
        assert_eq!(session.api_key.as_deref(), Some("sk-from-cred-env"));

        // 3. auth.json key still overrides ambient env var
        let _ambient = ScopedEnvVar::set("OPENAI_API_KEY", "sk-ambient-env", &_env_lock);
        mehh_coding_agent::auth::save_credential_async(
            "openai",
            &StoredCredential::ApiKey {
                key: Some("sk-auth-json-wins".to_string()),
                env: None,
            },
            Some(&auth_file),
        )
        .await
        .unwrap();
        refresh_session_api_key(&mut session, "openai", Some(&auth_file))
            .await
            .unwrap();
        assert_eq!(session.api_key.as_deref(), Some("sk-auth-json-wins"));
    }
}

