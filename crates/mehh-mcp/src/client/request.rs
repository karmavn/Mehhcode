use super::*;

const PROGRESS_CHANNEL_CAPACITY: usize = 64;
const DEFAULT_MAX_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);
#[cfg(not(test))]
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_millis(100);

fn spawn_cancel_notification(
    transport: Arc<dyn McpTransport>,
    request_id: &serde_json::Value,
    reason: &str,
) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let notif = JsonRpcNotification::new(
            "notifications/cancelled",
            Some(serde_json::json!({
                "requestId": request_id,
                "reason": reason,
            })),
        );
        handle.spawn(async move {
            let _ = tokio::time::timeout(
                CANCEL_NOTIFY_TIMEOUT,
                transport.send(JsonRpcMessage::Notification(notif)),
            )
            .await;
        });
    }
}

/// RAII cleanup for an in-flight request. If the caller's future is dropped
/// (external timeout, `select!`, task cancellation), the pending entries are
/// still removed and a best-effort `notifications/cancelled` is emitted.
struct PendingRequestGuard {
    pending: PendingRequestsMap,
    progress: ProgressSendersMap,
    transport: Arc<dyn McpTransport>,
    key: String,
    request_id: serde_json::Value,
    notify_cancel: bool,
    active: bool,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        lock_std(&self.pending).remove(&self.key);
        lock_std(&self.progress).remove(&self.key);
        if self.notify_cancel {
            spawn_cancel_notification(
                self.transport.clone(),
                &self.request_id,
                "cancelled",
            );
        }
    }
}

fn timeout_error(total: bool, idle: Duration, maximum: Duration) -> anyhow::Error {
    if total {
        anyhow::anyhow!(
            "MCP request timed out after max total duration of {}ms",
            maximum.as_millis()
        )
    } else {
        anyhow::anyhow!("MCP request timed out after {}ms", idle.as_millis())
    }
}

impl McpClient {
    /// Dispatches a JSON-RPC request to the server with options (timeout, cancellation, progress callback).
    pub async fn request_with_options(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
        options: McpRequestOptions,
    ) -> anyhow::Result<serde_json::Value> {
        let id = create_request_id();
        let key = id_to_key(&id);
        let (tx, mut rx) = oneshot::channel();
        let mut guard = PendingRequestGuard {
            pending: self.pending_requests.clone(),
            progress: self.progress_senders.clone(),
            transport: self.transport.clone(),
            key: key.clone(),
            request_id: id.clone(),
            notify_cancel: false,
            active: true,
        };
        {
            // Check closed state and register atomically under the same lock as close().
            let mut map = lock_std(&self.pending_requests);
            if self.is_closed.load(Ordering::SeqCst) {
                anyhow::bail!("MCP connection is closed");
            }
            map.insert(key.clone(), tx);
        }

        let mut progress_rx = options.on_progress.as_ref().map(|_| {
            let (progress_tx, rx) = tokio::sync::mpsc::channel(PROGRESS_CHANNEL_CAPACITY);
            let mut map = lock_std(&self.progress_senders);
            map.insert(key.clone(), progress_tx);
            rx
        });

        let mut request_params = params;
        if options.on_progress.is_some() {
            let obj = match request_params {
                Some(serde_json::Value::Object(mut map)) => {
                    let mut meta = match map.remove("_meta") {
                        Some(serde_json::Value::Object(m)) => m,
                        _ => serde_json::Map::new(),
                    };
                    meta.insert("progressToken".to_string(), id.clone());
                    map.insert("_meta".to_string(), serde_json::Value::Object(meta));
                    serde_json::Value::Object(map)
                }
                _ => serde_json::json!({
                    "_meta": {
                        "progressToken": id.clone()
                    }
                }),
            };
            request_params = Some(obj);
        }

        let timeout_dur = options.timeout.unwrap_or(Duration::from_secs(30));
        let max_total_dur = options
            .max_total_timeout
            .unwrap_or_else(|| DEFAULT_MAX_TOTAL_TIMEOUT.max(timeout_dur));
        let req = JsonRpcRequest::new(id.clone(), method, request_params);

        let cancel = options.cancel.clone().unwrap_or_default();
        let start = tokio::time::Instant::now();
        let total_deadline = start + max_total_dur;
        let deadline = (start + timeout_dur).min(total_deadline);
        let deadline_sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(deadline_sleep);

        // Arm cancel notification before polling `send_fut`: if the caller drops
        // this future after bytes are partially written/enqueued but before `send`
        // resolves, the server may still execute the request.
        guard.notify_cancel = !matches!(method, "initialize");
        let send_fut = self.transport.send(JsonRpcMessage::Request(req));
        tokio::pin!(send_fut);
        let mut sent = false;
        let mut is_timeout = false;
        let mut is_total_timeout = false;
        let mut is_cancelled = false;

        let res = loop {
            if !sent {
                tokio::select! {
                    send_res = &mut send_fut => {
                        match send_res {
                            Ok(()) => {
                                sent = true;
                            }
                            Err(e) => {
                                guard.notify_cancel = false;
                                break Err(anyhow::anyhow!("Failed to send MCP request: {e}"));
                            }
                        }
                    }
                    _ = &mut deadline_sleep => {
                        is_timeout = true;
                        is_total_timeout = tokio::time::Instant::now() >= total_deadline;
                        break Err(timeout_error(is_total_timeout, timeout_dur, max_total_dur));
                    }
                    _ = cancel.cancelled() => {
                        is_cancelled = true;
                        break Err(anyhow::anyhow!("MCP request cancelled"));
                    }
                }
            } else {
                tokio::select! {
                    response = &mut rx => {
                        if let (Some(cb), Some(ref mut prx)) = (&options.on_progress, progress_rx.as_mut()) {
                            while let Ok(prog) = prx.try_recv() {
                                cb(prog);
                            }
                        }
                        break match response {
                            Ok(Ok(val)) => Ok(val),
                            Ok(Err(err_msg)) => Err(anyhow::anyhow!("{err_msg}")),
                            Err(_) => Err(anyhow::anyhow!("MCP request sender dropped / connection closed")),
                        };
                    }
                    _ = &mut deadline_sleep => {
                        is_timeout = true;
                        is_total_timeout = tokio::time::Instant::now() >= total_deadline;
                        break Err(timeout_error(is_total_timeout, timeout_dur, max_total_dur));
                    }
                    _ = cancel.cancelled() => {
                        is_cancelled = true;
                        break Err(anyhow::anyhow!("MCP request cancelled"));
                    }
                    Some(prog) = async {
                        match progress_rx.as_mut() {
                            Some(prx) => prx.recv().await,
                            None => std::future::pending().await,
                        }
                    }, if progress_rx.is_some() => {
                        let now = tokio::time::Instant::now();
                        if now >= total_deadline {
                            is_timeout = true;
                            is_total_timeout = true;
                            break Err(timeout_error(true, timeout_dur, max_total_dur));
                        }
                        let next_deadline = (now + timeout_dur).min(total_deadline);
                        deadline_sleep.as_mut().reset(next_deadline);
                        if let Some(cb) = &options.on_progress {
                            cb(prog);
                        }
                    }
                }
            }
        };

        {
            lock_std(&self.pending_requests).remove(&key);
            if options.on_progress.is_some() {
                lock_std(&self.progress_senders).remove(&key);
            }
        }
        guard.active = false;

        match res {
            Ok(val) => Ok(val),
            Err(err) => {
                if sent && method != "initialize" && (is_cancelled || is_timeout) {
                    let reason = if is_cancelled {
                        "cancelled".to_string()
                    } else if is_total_timeout {
                        format!("max total timeout after {}ms", max_total_dur.as_millis())
                    } else {
                        format!("timeout after {}ms", timeout_dur.as_millis())
                    };
                    spawn_cancel_notification(self.transport.clone(), &id, &reason);
                }
                Err(err)
            }
        }
    }

    /// Dispatches a JSON-RPC request to the server and awaits the response.
    pub async fn request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> anyhow::Result<serde_json::Value> {
        self.request_with_options(
            method,
            params,
            McpRequestOptions {
                timeout,
                ..Default::default()
            },
        )
        .await
    }

    /// Sends a JSON-RPC notification message.
    pub async fn notify(&self, method: &str, params: Option<serde_json::Value>) -> anyhow::Result<()> {
        if self.is_closed.load(Ordering::SeqCst) {
            anyhow::bail!("MCP connection is closed");
        }
        let notif = JsonRpcNotification::new(method, params);
        self.transport.send(JsonRpcMessage::Notification(notif)).await
    }
}
