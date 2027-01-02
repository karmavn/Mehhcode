use super::*;

/// Removes an in-flight incoming server request from both tracking maps on task
/// completion or panic, so cancelled/panicking handlers never leak request IDs.
struct IncomingRequestGuard {
    incoming_map: Arc<std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>>,
    tasks_map: IncomingTasksMap,
    key: String,
}

impl Drop for IncomingRequestGuard {
    fn drop(&mut self) {
        lock_std(&self.incoming_map).remove(&self.key);
        lock_std(&self.tasks_map).remove(&self.key);
    }
}

const MAX_CONCURRENT_SERVER_REQUESTS: usize = 32;
#[cfg(test)]
const RESPONSE_FALLBACK_TIMEOUT: Duration = Duration::from_millis(100);
#[cfg(not(test))]
const RESPONSE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_FALLBACK_TASKS: usize = 32;
const MAX_CONSECUTIVE_READ_ERRORS: usize = 32;

fn notify_error_listeners(
    error_listeners: &Arc<std::sync::Mutex<Vec<ErrorListener>>>,
    closed: &Arc<AtomicBool>,
    msg: String,
) {
    if closed.load(Ordering::SeqCst) {
        return;
    }
    let listeners = {
        let list = lock_std(error_listeners);
        list.clone()
    };
    for listener in listeners {
        listener(msg.clone());
    }
}

pub(super) fn enqueue_response_with_timeout(
    writer_tx: &tokio::sync::mpsc::Sender<JsonRpcMessage>,
    resp: JsonRpcResponse,
    fallback_permits: &Arc<tokio::sync::Semaphore>,
    error_listeners: &Arc<std::sync::Mutex<Vec<ErrorListener>>>,
    closed: &Arc<AtomicBool>,
    timeout: Duration,
) {
    match writer_tx.try_send(JsonRpcMessage::Response(resp)) {
        Ok(()) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            notify_error_listeners(
                error_listeners,
                closed,
                "MCP writer channel closed; dropped server response".to_string(),
            );
        }
        Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) => {
            match (
                fallback_permits.clone().try_acquire_owned(),
                tokio::runtime::Handle::try_current(),
            ) {
                (Ok(permit), Ok(handle)) => {
                    let tx = writer_tx.clone();
                    let err_listeners = error_listeners.clone();
                    let closed_flag = closed.clone();
                    handle.spawn(async move {
                        let _permit = permit;
                        match tokio::time::timeout(timeout, tx.send(msg)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => notify_error_listeners(
                                &err_listeners,
                                &closed_flag,
                                "MCP writer channel closed while delivering buffered response"
                                    .to_string(),
                            ),
                            Err(_) => notify_error_listeners(
                                &err_listeners,
                                &closed_flag,
                                "Timed out waiting for MCP writer channel capacity; dropped response"
                                    .to_string(),
                            ),
                        }
                    });
                }
                _ => {
                    notify_error_listeners(
                        error_listeners,
                        closed,
                        "MCP writer fallback capacity exhausted; dropped server response"
                            .to_string(),
                    );
                }
            }
        }
    }
}

fn enqueue_response(
    writer_tx: &tokio::sync::mpsc::Sender<JsonRpcMessage>,
    resp: JsonRpcResponse,
    fallback_permits: &Arc<tokio::sync::Semaphore>,
    error_listeners: &Arc<std::sync::Mutex<Vec<ErrorListener>>>,
    closed: &Arc<AtomicBool>,
) {
    enqueue_response_with_timeout(
        writer_tx,
        resp,
        fallback_permits,
        error_listeners,
        closed,
        RESPONSE_FALLBACK_TIMEOUT,
    );
}

pub(super) struct ReaderContext {
    pub(super) transport_reader: Arc<dyn McpTransport>,
    pub(super) writer_tx: tokio::sync::mpsc::Sender<JsonRpcMessage>,
    pub(super) pending_reader: PendingRequestsMap,
    pub(super) progress_reader: ProgressSendersMap,
    pub(super) incoming_reader: Arc<std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>>,
    pub(super) incoming_tasks_reader: IncomingTasksMap,
    pub(super) handlers_reader: Arc<std::sync::Mutex<HashMap<String, RequestHandler>>>,
    pub(super) notif_reader: Arc<std::sync::Mutex<HashMap<String, Vec<NotificationListener>>>>,
    pub(super) err_reader: Arc<std::sync::Mutex<Vec<ErrorListener>>>,
    pub(super) close_reader: Arc<std::sync::Mutex<Vec<CloseListener>>>,
    pub(super) closed_reader: Arc<AtomicBool>,
    pub(super) roots_reader: Arc<Vec<McpRoot>>,
}

pub(super) fn spawn_reader_loop(ctx: ReaderContext) -> tokio::task::JoinHandle<()> {
    let ReaderContext {
        transport_reader,
        writer_tx,
        pending_reader,
        progress_reader,
        incoming_reader,
        incoming_tasks_reader,
        handlers_reader,
        notif_reader,
        err_reader,
        close_reader,
        closed_reader,
        roots_reader,
    } = ctx;
        let incoming_permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_SERVER_REQUESTS));
        let response_fallback_permits =
            Arc::new(tokio::sync::Semaphore::new(MAX_RESPONSE_FALLBACK_TASKS));
        let reader_handle = tokio::spawn(async move {
            let mut last_transport_err: Option<String> = None;
            let mut consecutive_read_errors: usize = 0;
            while let Some(msg_res) = transport_reader.recv().await {
                if msg_res.is_ok() {
                    last_transport_err = None;
                    consecutive_read_errors = 0;
                }
                match msg_res {
                    Ok(JsonRpcMessage::Response(resp)) => {
                        let key = id_to_key(&resp.id);
                        let mut map = lock_std(&pending_reader);
                        if let Some(tx) = map.remove(&key) {
                            if let Some(err) = resp.error {
                                let msg = if let Some(data) = err.data {
                                    format!("MCP error {}: {} (data: {data})", err.code, err.message)
                                } else {
                                    format!("MCP error {}: {}", err.code, err.message)
                                };
                                let _ = tx.send(Err(msg));
                            } else {
                                let val = resp.result.unwrap_or(serde_json::Value::Null);
                                let _ = tx.send(Ok(val));
                            }
                        }
                    }
                    Ok(JsonRpcMessage::Request(req)) => {
                        let handler = {
                            let map = lock_std(&handlers_reader);
                            map.get(&req.method).cloned()
                        };
                        if let Some(h) = handler {
                            let key = id_to_key(&req.id);
                            {
                                let inc = lock_std(&incoming_reader);
                                if inc.contains_key(&key) {
                                    let resp = JsonRpcResponse::error(
                                        req.id,
                                        -32600,
                                        format!("Duplicate in-flight request id: {key}"),
                                        None,
                                    );
                                    enqueue_response(
                                        &writer_tx,
                                        resp,
                                        &response_fallback_permits,
                                        &err_reader,
                                        &closed_reader,
                                    );
                                    continue;
                                }
                            }
                            let permit = match incoming_permits.clone().try_acquire_owned() {
                                Ok(p) => p,
                                Err(_) => {
                                    let resp = JsonRpcResponse::error(
                                        req.id,
                                        -32000,
                                        "Too many concurrent server requests",
                                        None,
                                    );
                                    enqueue_response(
                                        &writer_tx,
                                        resp,
                                        &response_fallback_permits,
                                        &err_reader,
                                        &closed_reader,
                                    );
                                    continue;
                                }
                            };
                            let cancel = tokio_util::sync::CancellationToken::new();
                            {
                                let mut inc = lock_std(&incoming_reader);
                                inc.insert(key.clone(), cancel.clone());
                            }
                            let writer_for_handler = writer_tx.clone();
                            let fallback_for_handler = response_fallback_permits.clone();
                            let errors_for_handler = err_reader.clone();
                            let closed_for_handler = closed_reader.clone();
                            let id_clone = req.id.clone();
                            let incoming_map = incoming_reader.clone();
                            let tasks_map = incoming_tasks_reader.clone();
                            let task_key = key.clone();
                            let mut tasks_guard = lock_std(&incoming_tasks_reader);
                            tasks_guard.retain(|_, h| !h.is_finished());
                            let handle = tokio::spawn(async move {
                                let _permit = permit;
                                let guard = IncomingRequestGuard {
                                    incoming_map,
                                    tasks_map,
                                    key: task_key,
                                };
                                let res = h(req.params, cancel).await;
                                let resp = match res {
                                    Ok(val) => JsonRpcResponse::success(id_clone, val),
                                    Err(e) => JsonRpcResponse::error(id_clone, -32603, e.to_string(), None),
                                };
                                enqueue_response(&writer_for_handler, resp, &fallback_for_handler,
                                    &errors_for_handler, &closed_for_handler);
                                drop(guard);
                            });
                            tasks_guard.insert(key, handle);
                        } else if req.method == "ping" {
                            let resp = JsonRpcResponse::success(req.id, serde_json::json!({}));
                            enqueue_response(
                                &writer_tx,
                                resp,
                                &response_fallback_permits,
                                &err_reader,
                                &closed_reader,
                            );
                        } else if req.method == "roots/list" {
                            let resp = JsonRpcResponse::success(
                                req.id,
                                serde_json::json!({ "roots": *roots_reader }),
                            );
                            enqueue_response(
                                &writer_tx,
                                resp,
                                &response_fallback_permits,
                                &err_reader,
                                &closed_reader,
                            );
                        } else {
                            let resp = JsonRpcResponse::error(
                                req.id,
                                -32601,
                                format!("Method not found: {}", req.method),
                                None,
                            );
                            enqueue_response(
                                &writer_tx,
                                resp,
                                &response_fallback_permits,
                                &err_reader,
                                &closed_reader,
                            );
                        }
                    }
                    Ok(JsonRpcMessage::Notification(notif)) => {
                        if notif.method == "notifications/progress" {
                            if let Some(params) = &notif.params {
                                if let Ok(prog) = serde_json::from_value::<McpProgressNotification>(params.clone()) {
                                    let key = id_to_key(&prog.progress_token);
                                    let tx = {
                                        let map = lock_std(&progress_reader);
                                        map.get(&key).cloned()
                                    };
                                    if let Some(tx) = tx {
                                        let _ = tx.try_send(prog);
                                    }
                                }
                            }
                        } else if notif.method == "notifications/cancelled" {
                            if let Some(params) = &notif.params {
                                if let Some(req_id) = params.get("requestId") {
                                    let key = id_to_key(req_id);
                                    let cancel_token = {
                                        let inc = lock_std(&incoming_reader);
                                        inc.get(&key).cloned()
                                    };
                                    if let Some(cancel) = cancel_token {
                                        cancel.cancel();
                                    }
                                }
                            }
                        }

                        let listeners = {
                            let map = lock_std(&notif_reader);
                            map.get(&notif.method).cloned().unwrap_or_default()
                        };
                        for listener in listeners {
                            listener(notif.params.clone());
                        }
                    }
                    Err(e) => {
                        consecutive_read_errors += 1;
                        if consecutive_read_errors >= MAX_CONSECUTIVE_READ_ERRORS {
                            let stop_msg = format!(
                                "MCP transport error: {e} (disconnecting after {consecutive_read_errors} consecutive errors)"
                            );
                            last_transport_err = Some(stop_msg.clone());
                            notify_error_listeners(&err_reader, &closed_reader, stop_msg);
                            break;
                        }
                        let err_msg = format!("MCP transport error: {e}");
                        last_transport_err = Some(err_msg.clone());
                        notify_error_listeners(&err_reader, &closed_reader, err_msg);
                    }
                }
            }
            let was_closed = closed_reader.swap(true, Ordering::SeqCst);
            let final_reason = last_transport_err.unwrap_or_else(|| "MCP connection closed".to_string());
            {
                let mut map = lock_std(&pending_reader);
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(final_reason.clone()));
                }
            }
            lock_std(&progress_reader).clear();
            for (_, token) in lock_std(&incoming_reader).drain() {
                token.cancel();
            }
            {
                let mut tasks = lock_std(&incoming_tasks_reader);
                for (_, handle) in tasks.drain() {
                    handle.abort();
                }
            }
            if !was_closed {
                let close_listeners = {
                    let list = lock_std(&close_reader);
                    list.clone()
                };
                for listener in close_listeners {
                    listener();
                }
            }
        });
        reader_handle
}
