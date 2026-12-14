use super::*;
use super::signals::{
    ManualCompactedPayload, ModelsDiscoveredPayload, OverflowCompactedPayload, ReadyForTurnPayload,
    TreeNavigatedPayload,
};

/// Scans `text` for `@"..."`, `@'...'`, and bare `@<non-whitespace>` tokens at
/// token boundaries (start-of-string or after whitespace) and expands them via
/// `process_file_arguments`, preserving all surrounding quotes, contractions,
/// newlines, indentation, and mid-word `@` (such as email addresses) verbatim.
pub(in crate::interactive) fn expand_prompt_with_files(
    cwd: &Path,
    text: &str,
) -> anyhow::Result<(String, Vec<UserContentBlock>)> {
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
                    let processed = crate::process_file_arguments(cwd, std::slice::from_ref(&token))?;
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
            UserContentBlock::Text(mehh_ai::TextContent {
                text: out.clone(),
                text_signature: None,
            }),
        );
    }
    Ok((out, blocks))
}

pub(in crate::interactive) async fn expand_prompt_with_files_async(
    cwd: &Path,
    text: &str,
) -> anyhow::Result<(String, Vec<UserContentBlock>)> {
    let cwd_owned = cwd.to_path_buf();
    let text_owned = text.to_string();
    tokio::task::spawn_blocking(move || expand_prompt_with_files(&cwd_owned, &text_owned))
        .await
        .map_err(|e| anyhow::anyhow!("@file expansion task failed: {e}"))?
}

#[derive(Clone)]
struct WorkerTargetSnapshot {
    model: mehh_ai::Model,
    provider: Arc<dyn mehh_ai::LlmProvider>,
    existing_key: Option<String>,
    is_same_provider: bool,
}

struct SummarizationTargetSnapshot {
    lead_model: mehh_ai::Model,
    lead_provider: Arc<dyn mehh_ai::LlmProvider>,
    lead_existing_key: Option<String>,
    has_explicit_key: bool,
    auxiliary: Option<WorkerTargetSnapshot>,
    worker: Option<WorkerTargetSnapshot>,
    estimated_input_tokens: usize,
    auth_file: Option<PathBuf>,
    models_file: Option<PathBuf>,
}

impl SummarizationTargetSnapshot {
    fn from_session(
        session: &AgentSession,
        estimated_input_tokens: usize,
        auth_file: Option<&Path>,
    ) -> Self {
        let lead_model = session.model.clone();
        let lead_provider = session.provider.clone();
        let lead_existing_key = session.api_key.clone();
        let has_explicit_key = session.has_explicit_api_key();
        let auth_file = auth_file
            .map(Path::to_path_buf)
            .or_else(|| session.auth_file().map(Path::to_path_buf));
        let models_file = session.models_file().map(Path::to_path_buf);
        let auxiliary = session.auxiliary_target().map(|aux| {
            let is_same_provider = aux.model.provider.eq_ignore_ascii_case(&lead_model.provider);
            let existing_key = aux
                .api_key
                .clone()
                .or_else(|| is_same_provider.then(|| lead_existing_key.clone()).flatten());
            WorkerTargetSnapshot {
                model: aux.model.clone(),
                provider: Arc::clone(&aux.provider),
                existing_key,
                is_same_provider,
            }
        });
        let worker = snapshot_worker_target(session, &lead_model.provider, &lead_existing_key);
        Self {
            lead_model,
            lead_provider,
            lead_existing_key,
            has_explicit_key,
            auxiliary,
            worker,
            estimated_input_tokens,
            auth_file,
            models_file,
        }
    }

    async fn resolve_candidate_target(
        candidate: &WorkerTargetSnapshot,
        estimated_input_tokens: usize,
        has_explicit_key: bool,
        auth_file: Option<&Path>,
        models_file: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<
        Option<(
            mehh_ai::Model,
            Arc<dyn mehh_ai::LlmProvider>,
            Option<String>,
            Option<(String, Option<String>)>,
        )>,
        String,
    > {
        if usize::try_from(candidate.model.context_window).unwrap_or(usize::MAX)
            < estimated_input_tokens.saturating_add(8192)
        {
            return Ok(None);
        }
        let key_outcome = tokio::select! {
            _ = cancel.cancelled() => return Err("Operation aborted".to_string()),
            res = AgentSession::refresh_resolved_api_key_outcome(
                &candidate.model.provider,
                &candidate.model.api,
                has_explicit_key && candidate.is_same_provider,
                auth_file,
                models_file,
            ) => res,
        };
        if cancel.is_cancelled() {
            return Err("Operation aborted".to_string());
        }
        if let Ok(outcome) = key_outcome {
            match outcome {
                crate::agent_session::ApiKeyRefreshOutcome::Resolved(Some(k)) => {
                    return Ok(Some((
                        candidate.model.clone(),
                        Arc::clone(&candidate.provider),
                        Some(k.clone()),
                        Some((candidate.model.provider.clone(), Some(k))),
                    )));
                }
                crate::agent_session::ApiKeyRefreshOutcome::Resolved(None) => {
                    if crate::agent_session::provider_allows_missing_api_key(&candidate.model) {
                        return Ok(Some((
                            candidate.model.clone(),
                            Arc::clone(&candidate.provider),
                            None,
                            Some((candidate.model.provider.clone(), None)),
                        )));
                    }
                }
                crate::agent_session::ApiKeyRefreshOutcome::Skip => {
                    if candidate.existing_key.is_some()
                        || crate::agent_session::provider_allows_missing_api_key(&candidate.model)
                    {
                        return Ok(Some((
                            candidate.model.clone(),
                            Arc::clone(&candidate.provider),
                            candidate.existing_key.clone(),
                            None,
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn resolve(
        self,
        cancel: &CancellationToken,
    ) -> Result<
        (
            mehh_ai::Model,
            Arc<dyn mehh_ai::LlmProvider>,
            Option<String>,
            Option<(String, Option<String>)>,
        ),
        String,
    > {
        for candidate in [self.auxiliary.as_ref(), self.worker.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(chosen) = Self::resolve_candidate_target(
                candidate,
                self.estimated_input_tokens,
                self.has_explicit_key,
                self.auth_file.as_deref(),
                self.models_file.as_deref(),
                cancel,
            )
            .await?
            {
                return Ok(chosen);
            }
        }

        let lead_key_outcome = tokio::select! {
            _ = cancel.cancelled() => return Err("Operation aborted".to_string()),
            res = AgentSession::refresh_resolved_api_key_outcome(
                &self.lead_model.provider,
                &self.lead_model.api,
                self.has_explicit_key,
                self.auth_file.as_deref(),
                self.models_file.as_deref(),
            ) => match res {
                Ok(k) => k,
                Err(e) => return Err(format!("Failed to resolve provider credentials: {e}")),
            },
        };
        if cancel.is_cancelled() {
            return Err("Operation aborted".to_string());
        }
        let (effective_key, refreshed_pair) = match &lead_key_outcome {
            crate::agent_session::ApiKeyRefreshOutcome::Resolved(k) => {
                (k.clone(), Some((self.lead_model.provider.clone(), k.clone())))
            }
            crate::agent_session::ApiKeyRefreshOutcome::Skip => {
                (self.lead_existing_key.clone(), None)
            }
        };
        Ok((
            self.lead_model,
            self.lead_provider,
            effective_key,
            refreshed_pair,
        ))
    }
}

fn snapshot_worker_target(
    session: &AgentSession,
    lead_provider: &str,
    lead_existing_key: &Option<String>,
) -> Option<WorkerTargetSnapshot> {
    let mgr = mehh_ai::lock_recover(&session.lead_worker);
    match (mgr.worker_model(), mgr.worker_provider()) {
        (Some(w), Some(wp)) => {
            let is_same_provider = w.provider.eq_ignore_ascii_case(lead_provider);
            let existing_key = mgr
                .worker_api_key
                .clone()
                .or_else(|| is_same_provider.then(|| lead_existing_key.clone()).flatten());
            Some(WorkerTargetSnapshot {
                model: w.clone(),
                provider: Arc::clone(wp),
                existing_key,
                is_same_provider,
            })
        }
        _ => None,
    }
}

/// Refreshes MCP tools, expands `@file` references, refreshes credentials, and runs optional
/// proactive compaction off the UI thread so the TUI and Ctrl+C remain responsive.
#[allow(clippy::too_many_arguments)]
pub(in crate::interactive) fn start_turn_preparation(
    session: &AgentSession,
    op_generation: u64,
    raw_expanded_cmd: String,
    original_submitted: String,
    cwd: PathBuf,
    mcp_refresh_targets: Option<Vec<crate::mcp_manager::McpToolRefreshTarget>>,
    auth_file: Option<&Path>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> tokio::task::AbortHandle {
    let cancel = CancellationToken::new();
    session.set_active_cancel_token(cancel.clone());

    let had_mcp_refresh = mcp_refresh_targets.is_some();
    let provider_name = session.model.provider.clone();
    let model_api = session.model.api.clone();
    let has_explicit_key = session.has_explicit_api_key();
    let auth_file = auth_file
        .map(Path::to_path_buf)
        .or_else(|| session.auth_file().map(Path::to_path_buf));
    let models_file = session.models_file().map(Path::to_path_buf);
    let existing_key = session.api_key.clone();
    let model = session.model.clone();
    let provider = session.provider.clone();
    let worker_snapshot = snapshot_worker_target(session, &provider_name, &existing_key);
    let auxiliary_snapshot: Option<WorkerTargetSnapshot> = session.auxiliary_target().map(|aux| {
        let is_same_provider = aux.model.provider.eq_ignore_ascii_case(&provider_name);
        let aux_existing_key = aux
            .api_key
            .clone()
            .or_else(|| is_same_provider.then(|| existing_key.clone()).flatten());
        WorkerTargetSnapshot {
            model: aux.model.clone(),
            provider: aux.provider.clone(),
            existing_key: aux_existing_key,
            is_same_provider,
        }
    });
    let worker_info = worker_snapshot
        .as_ref()
        .filter(|w| !w.is_same_provider)
        .map(|w| (w.model.provider.clone(), w.model.api.clone()));
    let proactive_prep = session.prepare_proactive_compaction();
    let moim_cache = session.moim_file_cache();
    let moim_trusted = session.trusted;
    let tx = agent_tx.clone();
    let tx_panic = agent_tx.clone();

    let handle = tokio::spawn(async move {
        let outcome = AssertUnwindSafe(async {
            let mcp_refresh_results = if let Some(targets) = mcp_refresh_targets {
                let res = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(AgentSignal::PrepAborted {
                            op_generation,
                            had_mcp_refresh,
                        });
                        return;
                    }
                    res = crate::mcp_manager::McpManager::fetch_server_tools_snapshot(targets) => res,
                };
                if cancel.is_cancelled() {
                    let _ = tx.send(AgentSignal::PrepAborted {
                        op_generation,
                        had_mcp_refresh,
                    });
                    return;
                }
                Some(res)
            } else {
                None
            };

            let file_res = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(AgentSignal::PrepAborted {
                        op_generation,
                        had_mcp_refresh,
                    });
                    return;
                }
                res = expand_prompt_with_files_async(&cwd, &raw_expanded_cmd) => res,
            };
            if cancel.is_cancelled() {
                let _ = tx.send(AgentSignal::PrepAborted {
                    op_generation,
                    had_mcp_refresh,
                });
                return;
            }
            let (prompt_text, blocks) = match file_res {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(AgentSignal::PrepFailed {
                        op_generation,
                        message: format!("Failed to attach @file: {e}"),
                        restore_editor_text: Some(original_submitted),
                        had_mcp_refresh,
                    });
                    return;
                }
            };

            if moim_trusted {
                let cwd_for_moim = cwd.clone();
                let cache_for_moim = Arc::clone(&moim_cache);
                let warm_fut = tokio::task::spawn_blocking(move || {
                    let _ = mehh_ai::lock_recover(&cache_for_moim).read_cached(&cwd_for_moim);
                });
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(AgentSignal::PrepAborted {
                            op_generation,
                            had_mcp_refresh,
                        });
                        return;
                    }
                    _ = warm_fut => {}
                }
            }

            let key_res = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(AgentSignal::PrepAborted {
                        op_generation,
                        had_mcp_refresh,
                    });
                    return;
                }
                res = AgentSession::refresh_resolved_api_key_outcome(
                    &provider_name,
                    &model_api,
                    has_explicit_key,
                    auth_file.as_deref(),
                    models_file.as_deref(),
                ) => res,
            };
            if cancel.is_cancelled() {
                let _ = tx.send(AgentSignal::PrepAborted {
                    op_generation,
                    had_mcp_refresh,
                });
                return;
            }
            let new_api_key = match key_res {
                Ok(k) => k,
                Err(e) => {
                    let _ = tx.send(AgentSignal::PrepFailed {
                        op_generation,
                        message: format!("Failed to resolve provider credentials: {e}"),
                        restore_editor_text: None,
                        had_mcp_refresh,
                    });
                    return;
                }
            };

            let mut new_worker_api_key = None;
            let mut worker_warning: Option<String> = None;
            if let Some((worker_provider, worker_api)) = worker_info {
                let w_res = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(AgentSignal::PrepAborted {
                            op_generation,
                            had_mcp_refresh,
                        });
                        return;
                    }
                    res = AgentSession::refresh_resolved_api_key_outcome(
                        &worker_provider,
                        &worker_api,
                        false,
                        auth_file.as_deref(),
                        models_file.as_deref(),
                    ) => res,
                };
                if cancel.is_cancelled() {
                    let _ = tx.send(AgentSignal::PrepAborted {
                        op_generation,
                        had_mcp_refresh,
                    });
                    return;
                }
                match w_res {
                    Ok(crate::agent_session::ApiKeyRefreshOutcome::Resolved(k)) => {
                        new_worker_api_key = Some((worker_provider, k));
                    }
                    Ok(crate::agent_session::ApiKeyRefreshOutcome::Skip) => {}
                    Err(e) => {
                        worker_warning = Some(format!(
                            "Warning: failed to resolve worker provider credentials: {e}"
                        ));
                    }
                }
            }

            let mut compaction = None;
            let mut warning = None;
            if let Some(prep) = proactive_prep {
                let effective_lead_key = match &new_api_key {
                    crate::agent_session::ApiKeyRefreshOutcome::Resolved(k) => k.as_deref(),
                    crate::agent_session::ApiKeyRefreshOutcome::Skip => existing_key.as_deref(),
                };
                let estimated_input_tokens =
                    crate::compaction::estimated_compaction_input_tokens(&prep);
                let aux_target = if let Some(ref a) = auxiliary_snapshot {
                    if a.is_same_provider {
                        let fits = usize::try_from(a.model.context_window).unwrap_or(usize::MAX)
                            >= estimated_input_tokens.saturating_add(8192);
                        (fits
                            && (effective_lead_key.is_some()
                                || crate::agent_session::provider_allows_missing_api_key(&a.model)))
                        .then_some((
                            a.model.clone(),
                            Arc::clone(&a.provider),
                            effective_lead_key.map(str::to_string),
                        ))
                    } else {
                        match SummarizationTargetSnapshot::resolve_candidate_target(
                            a,
                            estimated_input_tokens,
                            false,
                            auth_file.as_deref(),
                            models_file.as_deref(),
                            &cancel,
                        )
                        .await
                        {
                            Ok(opt) => opt.map(|(m, p, k, _)| (m, p, k)),
                            Err(_) => {
                                let _ = tx.send(AgentSignal::PrepAborted {
                                    op_generation,
                                    had_mcp_refresh,
                                });
                                return;
                            }
                        }
                    }
                } else {
                    None
                };
                let worker_target = if aux_target.is_none() {
                    worker_snapshot.as_ref().and_then(|w| {
                        let fits = usize::try_from(w.model.context_window).unwrap_or(usize::MAX)
                            >= estimated_input_tokens.saturating_add(8192);
                        if !fits {
                            return None;
                        }
                        let effective_worker_key: Option<&str> = if w.is_same_provider {
                            match &new_api_key {
                                crate::agent_session::ApiKeyRefreshOutcome::Resolved(k) => {
                                    k.as_deref()
                                }
                                crate::agent_session::ApiKeyRefreshOutcome::Skip => {
                                    w.existing_key.as_deref()
                                }
                            }
                        } else if let Some((_, ref k)) = new_worker_api_key {
                            k.as_deref()
                        } else if worker_warning.is_some() {
                            return None;
                        } else {
                            w.existing_key.as_deref()
                        };
                        (effective_worker_key.is_some()
                            || crate::agent_session::provider_allows_missing_api_key(&w.model))
                        .then_some((
                            w.model.clone(),
                            Arc::clone(&w.provider),
                            effective_worker_key.map(str::to_string),
                        ))
                    })
                } else {
                    None
                };
                let (sum_model, sum_provider, sum_key) = aux_target.or(worker_target).unwrap_or((
                    model.clone(),
                    Arc::clone(&provider),
                    effective_lead_key.map(str::to_string),
                ));
                match crate::compaction::compact_with_provider(
                    &prep,
                    &sum_model,
                    sum_provider.as_ref(),
                    sum_key.as_deref(),
                    None,
                    cancel.clone(),
                )
                .await
                {
                    Ok(summary) => {
                        compaction = Some((summary, prep.first_kept_entry_id, prep.tokens_before));
                    }
                    Err(e) => {
                        if cancel.is_cancelled() {
                            let _ = tx.send(AgentSignal::PrepAborted {
                                op_generation,
                                had_mcp_refresh,
                            });
                            return;
                        }
                        warning = Some(e.to_string());
                    }
                }
            }

            if cancel.is_cancelled() {
                let _ = tx.send(AgentSignal::PrepAborted {
                    op_generation,
                    had_mcp_refresh,
                });
            } else {
                let _ = tx.send(AgentSignal::ReadyForTurn(Box::new(ReadyForTurnPayload {
                    op_generation,
                    prompt_text,
                    blocks,
                    provider_name,
                    new_api_key,
                    new_worker_api_key,
                    compaction,
                    worker_warning,
                    warning,
                    mcp_refresh_results,
                    cancel,
                })));
            }
        })
        .catch_unwind()
        .await;

        if outcome.is_err() {
            let _ = tx_panic.send(AgentSignal::PrepFailed {
                op_generation,
                message: "turn preparation panicked".to_string(),
                restore_editor_text: None,
                had_mcp_refresh,
            });
        }
    });
    handle.abort_handle()
}

pub(in crate::interactive) fn start_overflow_compaction(
    session: &AgentSession,
    prep: crate::compaction::CompactionPreparation,
    original_messages: Vec<Message>,
    prefix_persisted: bool,
    auth_file: Option<&Path>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> tokio::task::AbortHandle {
    let cancel = CancellationToken::new();
    session.set_active_cancel_token(cancel.clone());

    let estimated_input_tokens = crate::compaction::estimated_compaction_input_tokens(&prep);
    let target_snapshot =
        SummarizationTargetSnapshot::from_session(session, estimated_input_tokens, auth_file);
    let tx = agent_tx.clone();
    let tx_panic = agent_tx.clone();
    let prep_meta = (prep.first_kept_entry_id.clone(), prep.tokens_before);

    let handle = tokio::spawn(async move {
        let res = AssertUnwindSafe(async {
            let (model, provider, effective_key, refreshed_pair) =
                match target_snapshot.resolve(&cancel).await {
                    Ok(v) => v,
                    Err(e) => return (Err(e), None),
                };
            let compact_res = crate::compaction::compact_with_provider(
                &prep,
                &model,
                provider.as_ref(),
                effective_key.as_deref(),
                None,
                cancel.clone(),
            )
            .await
            .map_err(|e| e.to_string());
            (compact_res, refreshed_pair)
        })
        .catch_unwind()
        .await;

        match res {
            Ok((compact_res, refreshed_api_key)) => {
                let cancelled = cancel.is_cancelled();
                let _ = tx.send(AgentSignal::OverflowCompacted(Box::new(
                    OverflowCompactedPayload {
                        original_messages,
                        prep: Some(prep_meta),
                        result: compact_res,
                        cancelled,
                        prefix_persisted,
                        refreshed_api_key,
                    },
                )));
            }
            Err(_) => {
                let _ = tx_panic.send(AgentSignal::Failed(
                    "overflow compaction panicked".to_string(),
                ));
            }
        }
    });
    handle.abort_handle()
}

pub(in crate::interactive) fn start_manual_compaction(
    session: &AgentSession,
    op_generation: u64,
    prep: crate::compaction::CompactionPreparation,
    custom_instructions: Option<String>,
    auth_file: Option<&Path>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> tokio::task::AbortHandle {
    let cancel = CancellationToken::new();
    session.set_active_cancel_token(cancel.clone());

    let estimated_input_tokens = crate::compaction::estimated_compaction_input_tokens(&prep);
    let target_snapshot =
        SummarizationTargetSnapshot::from_session(session, estimated_input_tokens, auth_file);
    let tx = agent_tx.clone();
    let tx_panic = agent_tx.clone();
    let prep_meta = (prep.first_kept_entry_id.clone(), prep.tokens_before);

    let handle = tokio::spawn(async move {
        let res = AssertUnwindSafe(async {
            let (model, provider, effective_key, refreshed_pair) =
                match target_snapshot.resolve(&cancel).await {
                    Ok(v) => v,
                    Err(e) => return (Err(e), None),
                };
            let compact_res = crate::compaction::compact_with_provider(
                &prep,
                &model,
                provider.as_ref(),
                effective_key.as_deref(),
                custom_instructions.as_deref(),
                cancel.clone(),
            )
            .await
            .map_err(|e| e.to_string());
            (compact_res, refreshed_pair)
        })
        .catch_unwind()
        .await;

        match res {
            Ok((compact_res, refreshed_api_key)) => {
                let cancelled = cancel.is_cancelled();
                let _ = tx.send(AgentSignal::ManualCompacted(Box::new(
                    ManualCompactedPayload {
                        op_generation,
                        prep: prep_meta,
                        result: compact_res,
                        cancelled,
                        refreshed_api_key,
                    },
                )));
            }
            Err(_) => {
                let _ = tx_panic.send(AgentSignal::PrepFailed {
                    op_generation,
                    message: "compaction panicked".to_string(),
                    restore_editor_text: None,
                    had_mcp_refresh: false,
                });
            }
        }
    });
    handle.abort_handle()
}

pub(in crate::interactive) fn start_tree_navigation(
    session: &AgentSession,
    op_generation: u64,
    entry_id: String,
    old_leaf_id: Option<String>,
    entries: Vec<crate::session::SessionEntry>,
    auth_file: Option<&Path>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> tokio::task::AbortHandle {
    let cancel = CancellationToken::new();
    session.set_active_cancel_token(cancel.clone());

    let estimated_input_tokens =
        crate::branch_summarization::prepare_branch_entries(&entries, usize::MAX).total_tokens;
    let target_snapshot =
        SummarizationTargetSnapshot::from_session(session, estimated_input_tokens, auth_file);
    let tx = agent_tx.clone();
    let tx_panic = agent_tx.clone();

    let handle = tokio::spawn(async move {
        let res = AssertUnwindSafe(async {
            let (model, provider, effective_key, refreshed_pair) =
                match target_snapshot.resolve(&cancel).await {
                    Ok(v) => v,
                    Err(e) => return (Err(e), None),
                };
            let sum_res = crate::branch_summarization::generate_branch_summary(
                &entries,
                &model,
                provider.as_ref(),
                effective_key.as_deref(),
                None,
                None,
                cancel.clone(),
            )
            .await
            .map_err(|e| e.to_string());
            (sum_res, refreshed_pair)
        })
        .catch_unwind()
        .await;

        match res {
            Ok((result, refreshed_api_key)) => {
                let cancelled = cancel.is_cancelled();
                let _ = tx.send(AgentSignal::TreeNavigated(Box::new(TreeNavigatedPayload {
                    op_generation,
                    entry_id,
                    old_leaf_id,
                    result,
                    cancelled,
                    refreshed_api_key,
                })));
            }
            Err(_) => {
                let _ = tx_panic.send(AgentSignal::PrepFailed {
                    op_generation,
                    message: "branch navigation panicked".to_string(),
                    restore_editor_text: None,
                    had_mcp_refresh: false,
                });
            }
        }
    });
    handle.abort_handle()
}

/// Starts an agent turn in a background task and streams its events to the UI loop.
pub(in crate::interactive) fn start_turn(
    session: &AgentSession,
    state: &mut InteractiveState,
    text: &str,
    blocks: Vec<UserContentBlock>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) {
    state.turn_start_idx = Some(state.items.len());
    state.last_turn_error = None;
    let mut content_blocks = blocks;
    if (!text.is_empty() || content_blocks.is_empty())
        && !content_blocks
            .iter()
            .any(|b| matches!(b, UserContentBlock::Text(_)))
    {
        content_blocks.insert(
            0,
            UserContentBlock::Text(mehh_ai::TextContent {
                text: text.to_string(),
                text_signature: None,
            }),
        );
    }
    let (user_msg, history, config) =
        session.prepare_prompt_content(UserContent::Blocks(content_blocks));

    let tx_events = agent_tx.clone();
    let tx_done = agent_tx.clone();
    let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
        let _ = tx_events.send(AgentSignal::Event(Box::new(ev)));
    });

    let handle = tokio::spawn(async move {
        // A panic inside the agent loop must not wedge the UI: it is reported as a
        // failed turn so the loop can return to the prompt.
        let outcome = AssertUnwindSafe(run_agent_loop(
            vec![user_msg],
            history,
            config,
            Some(on_event),
        ))
        .catch_unwind()
        .await;

        match outcome {
            Ok(messages) => {
                let _ = tx_done.send(AgentSignal::Finished(messages));
            }
            Err(_) => {
                let _ = tx_done.send(AgentSignal::Failed("the agent loop panicked".to_string()));
            }
        }
    });
    state.push_turn_handle(handle.abort_handle());

    state.is_busy = true;
    state.status = Some("Working...".to_string());
}

/// Resumes an agent loop after mid-turn overflow compaction without inserting a new UserMessage.
pub(super) fn start_continuation_turn(
    session: &AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) {
    state.last_turn_error = None;
    let (_unused, history, config) =
        session.prepare_prompt_content(UserContent::Text(String::new()));

    let tx_events = agent_tx.clone();
    let tx_done = agent_tx.clone();
    let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
        let _ = tx_events.send(AgentSignal::Event(Box::new(ev)));
    });

    let handle = tokio::spawn(async move {
        let outcome = AssertUnwindSafe(run_agent_loop(
            Vec::new(),
            history,
            config,
            Some(on_event),
        ))
        .catch_unwind()
        .await;

        match outcome {
            Ok(messages) => {
                let _ = tx_done.send(AgentSignal::Finished(messages));
            }
            Err(_) => {
                let _ = tx_done.send(AgentSignal::Failed("the agent loop panicked".to_string()));
            }
        }
    });
    state.push_turn_handle(handle.abort_handle());

    state.is_busy = true;
    state.status = Some("Continuing after compaction...".to_string());
}

/// Spawns an interactive OAuth login flow off the TUI event loop so Ctrl+C and rendering stay live.
pub(super) fn spawn_oauth_login(
    provider: &str,
    auth_file: Option<PathBuf>,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> tokio::task::AbortHandle {
    let provider_owned = provider.to_string();
    state.push_item(TranscriptItem::System(format!(
        "Starting OAuth login for {provider_owned}..."
    )));
    let tx_prompt = agent_tx.clone();
    let tx_done = agent_tx.clone();
    let handle = tokio::spawn(async move {
        let res = perform_login_with_prompt(
            &provider_owned,
            None,
            auth_file.as_deref(),
            move |msg| {
                let _ = tx_prompt.send(AgentSignal::SystemMessage(msg));
            },
        )
        .await
        .map_err(|e| e.to_string());
        let _ = tx_done.send(AgentSignal::LoginCompleted {
            provider: provider_owned,
            result: res,
        });
    });
    handle.abort_handle()
}

/// Spawns an MCP OAuth PKCE flow off the TUI event loop.
pub(super) fn spawn_mcp_auth(
    name: &str,
    mcp_manager: Option<&McpManager>,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> Option<tokio::task::AbortHandle> {
    let Some(mgr) = mcp_manager else {
        state.push_item(TranscriptItem::System(
            "MCP is not enabled for this session.".to_string(),
        ));
        return None;
    };
    let (url, auth_store, sandbox) = match mgr.prepare_server_oauth_with_sandbox(name) {
        Ok(v) => v,
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "MCP authentication failed for '{name}': {e}"
            )));
            return None;
        }
    };
    let server = name.to_string();
    state.push_item(TranscriptItem::System(format!(
        "Starting MCP OAuth authentication for '{server}'..."
    )));
    let tx_prompt = agent_tx.clone();
    let tx_done = agent_tx.clone();
    let handle = tokio::spawn(async move {
        let res = McpManager::complete_server_oauth_flow_with_sandbox(
            &server,
            &url,
            &auth_store,
            sandbox.as_ref(),
            |auth_url| {
                let _ = tx_prompt.send(AgentSignal::SystemMessage(format!(
                    "Open the following URL to authenticate:\n{auth_url}"
                )));
            },
        )
        .await
        .map_err(|e| e.to_string());
        let _ = tx_done.send(AgentSignal::McpAuthCompleted { server, result: res });
    });
    Some(handle.abort_handle())
}

/// Spawns MCP server reconnection off the TUI event loop so rendering and Ctrl+C stay live.
pub(in crate::interactive) fn spawn_mcp_reconnect(
    target: Option<&str>,
    mcp_manager: Option<&McpManager>,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> Option<tokio::task::AbortHandle> {
    let Some(mgr) = mcp_manager else {
        state.push_item(TranscriptItem::System(
            "MCP is not enabled for this session.".to_string(),
        ));
        return None;
    };
    let plan = match mgr.prepare_reconnect_plan(target) {
        Ok(p) => p,
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "Reconnected 0 MCP server(s) — errors: {e}"
            )));
            return None;
        }
    };
    let status_target = target.unwrap_or("all configured servers");
    state.push_item(TranscriptItem::System(format!(
        "Reconnecting MCP ({status_target})..."
    )));
    state.mcp_reconnect_generation = state.mcp_reconnect_generation.wrapping_add(1);
    state.mcp_reconnect_fail_closed = false;
    let generation = state.mcp_reconnect_generation;
    if let Some(prev) = state.mcp_reconnect_handle.take() {
        prev.abort();
    }
    let tx_done = agent_tx.clone();
    let handle = tokio::spawn(async move {
        let res = AssertUnwindSafe(McpManager::execute_reconnect_plan(plan))
            .catch_unwind()
            .await;
        match res {
            Ok(outcomes) => {
                let _ = tx_done.send(AgentSignal::McpReconnected {
                    generation,
                    outcomes,
                });
            }
            Err(_) => {
                let _ = tx_done.send(AgentSignal::McpReconnectPanicked { generation });
            }
        }
    });
    let abort = handle.abort_handle();
    state.mcp_reconnect_handle = Some(abort.clone());
    Some(abort)
}

pub(in crate::interactive) async fn spawn_pending_mcp_reconnect(
    kind: super::super::state::PendingMcpReconnect,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> Option<tokio::task::AbortHandle> {
    let mgr = mcp_manager?;
    if let super::super::state::PendingMcpReconnect::Servers(names) = kind {
        let plan = match mgr.prepare_reconnect_plan_for_servers(&names) {
            Ok(p) if !p.targets.is_empty() => p,
            Ok(_) => return None,
            Err(e) => {
                state.push_item(TranscriptItem::System(format!(
                    "Reconnected 0 MCP server(s) — errors: {e}"
                )));
                return None;
            }
        };
        let label = if plan.targets.len() == 1 {
            plan.targets[0].server.clone()
        } else {
            format!("{} servers", plan.targets.len())
        };
        state.push_item(TranscriptItem::System(format!(
            "Reconnecting MCP ({label})..."
        )));
        state.mcp_reconnect_generation = state.mcp_reconnect_generation.wrapping_add(1);
        state.mcp_reconnect_fail_closed = false;
        let generation = state.mcp_reconnect_generation;
        if let Some(prev) = state.mcp_reconnect_handle.take() {
            prev.abort();
        }
        let tx_done = agent_tx.clone();
        let handle = tokio::spawn(async move {
            let res = AssertUnwindSafe(McpManager::execute_reconnect_plan(plan))
                .catch_unwind()
                .await;
            match res {
                Ok(outcomes) => {
                    let _ = tx_done.send(AgentSignal::McpReconnected {
                        generation,
                        outcomes,
                    });
                }
                Err(_) => {
                    let _ = tx_done.send(AgentSignal::McpReconnectPanicked { generation });
                }
            }
        });
        let abort = handle.abort_handle();
        state.mcp_reconnect_handle = Some(abort.clone());
        return Some(abort);
    }
    let (plan, notice) = match kind {
        super::super::state::PendingMcpReconnect::Sandbox { announce } => (
            mgr.prepare_sandbox_reconnect_plan(),
            announce.then_some("Applying updated sandbox policy to MCP server(s)..."),
        ),
        super::super::state::PendingMcpReconnect::FullReload => match mgr.prepare_reconnect_plan(None)
        {
            Ok(p) => (p, Some("Reconnecting all configured MCP servers...")),
            Err(e) => {
                state.push_item(TranscriptItem::System(format!(
                    "Failed to prepare MCP reconnect: {e}"
                )));
                return None;
            }
        },
        super::super::state::PendingMcpReconnect::Servers(_) => unreachable!(),
    };
    if plan.targets.is_empty() {
        state.cancel_active_mcp_reconnect();
        return None;
    }
    state.mcp_reconnect_generation = state.mcp_reconnect_generation.wrapping_add(1);
    state.mcp_reconnect_fail_closed = true;
    let generation = state.mcp_reconnect_generation;
    if let Some(prev) = state.mcp_reconnect_handle.take() {
        prev.abort();
    }
    let target_names: Vec<String> = plan.targets.iter().map(|t| t.server.clone()).collect();
    // Fail-closed eviction closes old transports and hides their tools before spawning reconnect.
    mgr.evict_clients_for_reconnect(&target_names).await;
    state.mcp_summaries = mgr.summaries().to_vec();
    sync_mcp_tools(session, mgr.tools().to_vec());

    if let Some(text) = notice {
        state.push_item(TranscriptItem::System(text.to_string()));
    }
    let tx_done = agent_tx.clone();
    let handle = tokio::spawn(async move {
        let res = AssertUnwindSafe(McpManager::execute_reconnect_plan(plan))
            .catch_unwind()
            .await;
        match res {
            Ok(outcomes) => {
                let _ = tx_done.send(AgentSignal::McpSandboxReconnected {
                    generation,
                    outcomes,
                });
            }
            Err(_) => {
                let _ = tx_done.send(AgentSignal::McpSandboxReconnectPanicked {
                    generation,
                    servers: target_names,
                });
            }
        }
    });
    let abort = handle.abort_handle();
    state.mcp_reconnect_handle = Some(abort.clone());
    Some(abort)
}

async fn finish_mcp_reconnect_with_policy(
    outcomes: Vec<(String, crate::mcp_manager::McpReconnectTargetResult)>,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    drop_on_failure: bool,
) {
    let Some(mgr) = mcp_manager else {
        return;
    };
    let summaries = mgr
        .apply_reconnect_outcomes_with_policy(outcomes, drop_on_failure)
        .await;
    let count = summaries.iter().filter(|s| s.error.is_none()).count();
    let errors: Vec<String> = summaries
        .iter()
        .filter_map(|s| s.error.as_ref().map(|e| format!("{}: {e}", s.server)))
        .collect();
    state.mcp_summaries = mgr.summaries().to_vec();
    let tools = mgr.tools().to_vec();
    sync_mcp_tools(session, tools);
    let mut msg = format!("Reconnected {count} MCP server(s)");
    if !errors.is_empty() {
        msg.push_str(&format!(" — errors: {}", errors.join(", ")));
    }
    state.push_item(TranscriptItem::System(msg));
}

pub(in crate::interactive) async fn finish_mcp_reconnect_signal(
    generation: u64,
    outcomes: Vec<(String, crate::mcp_manager::McpReconnectTargetResult)>,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if generation != state.mcp_reconnect_generation {
        for (_, outcome) in outcomes {
            if let crate::mcp_manager::McpReconnectTargetResult::Connected { client, .. } = outcome
            {
                tokio::spawn(async move {
                    let _ = client.close().await;
                });
            }
        }
        return;
    }
    state.mcp_reconnect_handle = None;
    state.mcp_reconnect_fail_closed = false;
    finish_mcp_reconnect_with_policy(
        outcomes,
        mcp_manager,
        session,
        state,
        false,
    )
    .await;
}

pub(in crate::interactive) fn finish_mcp_reconnect_panicked_signal(
    generation: u64,
    state: &mut InteractiveState,
) {
    if generation != state.mcp_reconnect_generation {
        return;
    }
    state.mcp_reconnect_handle = None;
    state.mcp_reconnect_fail_closed = false;
    state.push_item(TranscriptItem::System(
        "MCP reconnect failed unexpectedly (task panicked).".to_string(),
    ));
}

pub(in crate::interactive) async fn finish_mcp_sandbox_reconnect_signal(
    generation: u64,
    outcomes: Vec<(String, crate::mcp_manager::McpReconnectTargetResult)>,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if generation != state.mcp_reconnect_generation {
        for (_, outcome) in outcomes {
            if let crate::mcp_manager::McpReconnectTargetResult::Connected { client, .. } = outcome
            {
                tokio::spawn(async move {
                    let _ = client.close().await;
                });
            }
        }
        return;
    }
    state.mcp_reconnect_handle = None;
    state.mcp_reconnect_fail_closed = false;
    finish_mcp_reconnect_with_policy(
        outcomes,
        mcp_manager,
        session,
        state,
        true,
    )
    .await;
}

pub(in crate::interactive) async fn finish_mcp_sandbox_reconnect_panicked_signal(
    generation: u64,
    servers: Vec<String>,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if generation != state.mcp_reconnect_generation {
        return;
    }
    state.mcp_reconnect_handle = None;
    state.mcp_reconnect_fail_closed = false;
    let outcomes = servers
        .into_iter()
        .map(|srv| {
            (
                srv,
                crate::mcp_manager::McpReconnectTargetResult::Failed(
                    "MCP reconnect task panicked".to_string(),
                ),
            )
        })
        .collect();
    finish_mcp_reconnect_with_policy(
        outcomes,
        mcp_manager,
        session,
        state,
        true,
    )
    .await;
}

/// Spawns MCP resource listing off the TUI event loop.
pub(in crate::interactive) fn spawn_mcp_resources(
    mcp_manager: Option<&McpManager>,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> Option<tokio::task::AbortHandle> {
    let Some(mgr) = mcp_manager else {
        state.push_item(TranscriptItem::System(
            "MCP is not enabled for this session.".to_string(),
        ));
        return None;
    };
    let registry = mgr.registry();
    let tx_done = agent_tx.clone();
    let handle = tokio::spawn(async move {
        let outcome = AssertUnwindSafe(async move {
            let entries = registry.read().await.clone();
            if entries.is_empty() {
                return "No MCP servers are connected.".to_string();
            }
            let mut out = String::from("MCP Resources:\n");
            for (server, client) in entries {
                match client.list_resources().await {
                    Ok(resources) if resources.is_empty() => {
                        out.push_str(&format!("  - {server}: no resources\n"));
                    }
                    Ok(resources) => {
                        for r in resources {
                            out.push_str(&format!("  - {server}: {} ({})\n", r.name, r.uri));
                        }
                    }
                    Err(e) => {
                        out.push_str(&format!("  - {server}: error: {e}\n"));
                    }
                }
            }
            out.trim_end().to_string()
        })
        .catch_unwind()
        .await;
        let msg = match outcome {
            Ok(text) => text,
            Err(_) => "Failed to list MCP resources (task panicked).".to_string(),
        };
        let _ = tx_done.send(AgentSignal::SystemMessage(msg));
    });
    Some(handle.abort_handle())
}

pub(in crate::interactive) fn finish_mcp_auth_signal(
    server: String,
    result: Result<(), String>,
    mcp_manager: Option<&McpManager>,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> Option<tokio::task::AbortHandle> {
    match result {
        Ok(()) => {
            if mcp_manager.is_some() {
                if state.mcp_reconnect_fail_closed
                    || matches!(
                        state.pending_mcp_reconnect,
                        Some(
                            super::super::state::PendingMcpReconnect::Sandbox { .. }
                                | super::super::state::PendingMcpReconnect::FullReload
                        )
                    )
                {
                    state.push_item(TranscriptItem::System(format!(
                        "Authenticated MCP server '{server}'; queued fail-closed reconnect for all configured servers..."
                    )));
                    state.queue_mcp_reconnect(super::super::state::PendingMcpReconnect::FullReload);
                    None
                } else if state.mcp_reconnect_handle.is_some()
                    || state.pending_mcp_reconnect.is_some()
                {
                    state.push_item(TranscriptItem::System(format!(
                        "Authenticated MCP server '{server}'; queued reconnect..."
                    )));
                    state.queue_mcp_reconnect(super::super::state::PendingMcpReconnect::Servers(
                        vec![server],
                    ));
                    None
                } else {
                    state.push_item(TranscriptItem::System(format!(
                        "Authenticated MCP server '{server}'; reconnecting..."
                    )));
                    spawn_mcp_reconnect(Some(&server), mcp_manager, state, agent_tx)
                }
            } else {
                state.push_item(TranscriptItem::System(format!(
                    "Authenticated MCP server '{server}'"
                )));
                None
            }
        }
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "MCP authentication failed for '{server}': {e}"
            )));
            None
        }
    }
}


/// Applies one cycle step on a setting row, syncs runtime state, persists it,
/// and updates the inline status banner inside `SettingsList`.
pub(in crate::interactive) async fn cycle_active_setting_and_refresh(
    id: &str,
    forward: bool,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if id == "permission_mode" {
        session.settings.permission_mode = Some(session.inspection_manager.mode().await);
    } else if id == "default_thinking_level" && session.settings.default_thinking_level.is_none() {
        session.settings.default_thinking_level = Some(
            session
                .effective_thinking_level()
                .unwrap_or(ThinkingLevel::Off),
        );
    }
    let sb_before = session.sandbox_mcp_state_snapshot();
    let status = match apply_setting_cycle_dir(id, forward, session, state) {
        Ok(msg) => {
            if session.sandbox_mcp_state_snapshot() != sb_before {
                state.queue_mcp_reconnect(super::super::state::PendingMcpReconnect::Sandbox {
                    announce: true,
                });
            }
            if id == "permission_mode" {
                if let Some(mode) = session.settings.permission_mode {
                    session.set_permission_mode(mode).await;
                }
            }
            match persist_settings_keys_async(
                session.settings.clone(),
                vec![id.to_string()],
                state.settings_file.clone(),
            )
            .await
            {
                Ok(()) => (format!("Saved: {msg}"), false),
                Err(e) => (format!("{msg} (save failed: {e})"), true),
            }
        }
        Err(e) => (format!("Failed: {e}"), true),
    };
    let snapshot = effective_settings_snapshot(session).await;
    refresh_settings_selector_with_status(
        state,
        &snapshot,
        Some(id),
        Some(status),
        session.trusted && !session.no_approve(),
    );
}

/// Spawns background live model discovery for one provider and delivers [`AgentSignal::ModelsDiscovered`].
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_model_discovery(
    batch_id: u64,
    provider: String,
    base_url: String,
    api_override: Option<String>,
    custom_headers: Option<std::collections::HashMap<String, String>>,
    auth_file: Option<PathBuf>,
    fallback_key: Option<String>,
    discovered_file: Option<PathBuf>,
    client: Result<reqwest::Client, String>,
    cancel: CancellationToken,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> tokio::task::AbortHandle {
    let tx = agent_tx.clone();
    let tx_panic = agent_tx.clone();
    let provider_panic = provider.clone();
    let handle = tokio::spawn(async move {
        let outcome = AssertUnwindSafe(async move {
            let resolved_key = tokio::select! {
                _ = cancel.cancelled() => return,
                res = crate::auth::resolve_api_key_async(&provider, None, auth_file.as_deref()) => {
                    match res {
                        Ok(Some(k)) => Some(k),
                        Ok(None) => fallback_key,
                        Err(e) => {
                            if !cancel.is_cancelled() {
                                let _ = tx.send(AgentSignal::ModelsDiscovered(Box::new(
                                    ModelsDiscoveredPayload {
                                        batch_id,
                                        provider,
                                        result: Err(format!("Failed to resolve credentials: {e}")),
                                    },
                                )));
                            }
                            return;
                        }
                    }
                }
            };

            let result = match client {
                Ok(client) => {
                    let fetch_res = tokio::select! {
                        _ = cancel.cancelled() => return,
                        res = mehh_ai::fetch_provider_models_with_headers(
                            &client,
                            &provider,
                            &base_url,
                            resolved_key.as_deref(),
                            api_override.as_deref(),
                            custom_headers.as_ref(),
                        ) => res,
                    };
                    match fetch_res {
                        Ok(models) => {
                            match crate::models_config::save_discovered_provider_models_cancellable_async(
                                &provider,
                                &models,
                                discovered_file.as_deref(),
                                cancel.clone(),
                            )
                            .await
                            {
                                Ok(true) => Ok((models, None)),
                                Ok(false) => return,
                                Err(e) => {
                                    let warn = format!(
                                        "Fetched {} models for {}, failed to save cache: {e}",
                                        models.len(),
                                        provider
                                    );
                                    Ok((models, Some(warn)))
                                }
                            }
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            };
            if !cancel.is_cancelled() {
                let _ = tx.send(AgentSignal::ModelsDiscovered(Box::new(
                    ModelsDiscoveredPayload {
                        batch_id,
                        provider,
                        result,
                    },
                )));
            }
        })
        .catch_unwind()
        .await;

        if outcome.is_err() {
            let _ = tx_panic.send(AgentSignal::ModelsDiscovered(Box::new(
                ModelsDiscoveredPayload {
                    batch_id,
                    provider: provider_panic,
                    result: Err("live model discovery panicked".to_string()),
                },
            )));
        }
    });
    handle.abort_handle()
}

/// Starts background model discovery for `"__all__"` connected providers or a specific provider.
pub(in crate::interactive) async fn trigger_model_refresh(
    target: &str,
    session: &AgentSession,
    state: &mut InteractiveState,
    open_picker: bool,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) {
    let (reg, warn) = load_interactive_registry(state);
    if let Some(w) = warn {
        state.push_item(TranscriptItem::System(w));
    }
    let providers: Vec<String> = if target == "__all__" {
        let (connected, err) = connected_providers_with_session(session, state, &reg);
        if let Some(e) = err {
            state.push_item(TranscriptItem::System(e));
        }
        connected
            .into_iter()
            .filter(|c| !c.provider_id.eq_ignore_ascii_case("faux"))
            .map(|c| c.provider_id)
            .collect()
    } else {
        vec![target.trim().to_ascii_lowercase()]
    };
    trigger_providers_model_refresh_with_registry(
        providers,
        &reg,
        session,
        state,
        open_picker,
        agent_tx,
    );
}

/// Starts background model discovery for an explicit list of provider IDs.
pub(in crate::interactive) fn trigger_providers_model_refresh_with_registry(
    providers: Vec<String>,
    reg: &crate::models_config::ModelRegistry,
    session: &AgentSession,
    state: &mut InteractiveState,
    open_picker: bool,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) {
    state.cancel_active_discovery();
    let batch_id = state.discovery_batch_id;
    let batch_cancel = CancellationToken::new();

    if providers.is_empty() {
        if open_picker && !state.has_tool_approval() {
            open_connect_provider_selector(session, state);
        }
        return;
    }

    let client_res: Result<reqwest::Client, String> = match state.discovery_client.as_ref() {
        Some(c) => Ok(c.clone()),
        None => match mehh_ai::build_safe_http_client(
            mehh_ai::DnsPolicy::AllowPrivate,
            Duration::from_secs(10),
            Some(Duration::from_secs(10)),
        ) {
            Ok(c) => {
                state.discovery_client = Some(c.clone());
                Ok(c)
            }
            Err(e) => Err(e.to_string()),
        },
    };

    let single_target = providers.len() == 1;
    let mut launched_providers = Vec::new();
    for prov in providers {
        if !reg.provider_supports_live_discovery(&prov) {
            if single_target {
                state.push_item(TranscriptItem::System(format!(
                    "Provider '{prov}' does not support live /models discovery."
                )));
            }
            continue;
        }
        let cfg = reg.provider_config(&prov);
        let base_url = cfg
            .and_then(|c| c.base_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| mehh_ai::find_provider_spec(&prov).map(|s| s.default_base_url.to_string()))
            .or_else(|| mehh_ai::default_base_url(&prov).map(str::to_string));

        let Some(base_url) = base_url else {
            state.push_item(TranscriptItem::System(format!(
                "No base URL known for provider '{prov}'."
            )));
            continue;
        };

        let api_override = cfg
            .and_then(|c| c.api.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let fallback_key = reg.provider_api_key(&prov).map(str::to_string).or_else(|| {
            session
                .model
                .provider
                .eq_ignore_ascii_case(&prov)
                .then(|| session.api_key.clone())
                .flatten()
        });

        let custom_headers = cfg.and_then(|c| c.headers.clone());
        let handle = spawn_model_discovery(
            batch_id,
            prov.clone(),
            base_url,
            api_override,
            custom_headers,
            state.auth_file.clone(),
            fallback_key,
            state.discovered_models_file.clone(),
            client_res.clone(),
            batch_cancel.clone(),
            agent_tx,
        );
        state.discovery_handles.push(handle);
        launched_providers.push(prov);
    }

    let launched = launched_providers.len();
    if launched > 0 {
        state.discovery_cancel = Some(batch_cancel);
        state.discovery_pending = launched;
        state.discovery_open_picker = open_picker;
        state.discovery_status = Some(if launched == 1 {
            format!("Fetching models for {}...", launched_providers[0])
        } else {
            format!("Fetching models for {launched} providers...")
        });
    } else if open_picker && !state.is_busy && !state.has_tool_approval() && state.selector.is_none() {
        open_model_selector(session, state);
    }
}
