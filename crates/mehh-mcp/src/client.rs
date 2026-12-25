//! High-level MCP client handling handshake, tool invocation, and resource management.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Mutex, RwLock};

use crate::jsonrpc::{
    create_request_id, id_to_key, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse,
};
use crate::transport::McpTransport;

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// Root path exposed to the MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpRoot {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Annotations providing execution hints about an MCP tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// Information describing a tool registered on an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(alias = "input_schema")]
    pub input_schema: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
}

/// Information describing a resource hosted by an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceInfo {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(alias = "mime_type")]
    pub mime_type: Option<String>,
}

/// Content blocks returned from MCP tool calls or resource reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum McpContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType", alias = "mime_type")]
        mime_type: String,
    },
    #[serde(rename = "audio")]
    Audio {
        data: String,
        #[serde(rename = "mimeType", alias = "mime_type")]
        mime_type: String,
    },
    #[serde(rename = "resource_link")]
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(
            default,
            rename = "mimeType",
            alias = "mime_type",
            skip_serializing_if = "Option::is_none"
        )]
        mime_type: Option<String>,
    },
    #[serde(rename = "resource")]
    Resource {
        resource: serde_json::Value,
    },
    #[serde(other)]
    Unknown,
}

/// Result returned from an MCP `tools/call` invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpCallToolResult {
    #[serde(default)]
    pub content: Vec<McpContentBlock>,
    #[serde(default, alias = "is_error")]
    pub is_error: bool,
    #[serde(default, alias = "structured_content", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<serde_json::Value>,
}

/// Progress notification payload from the MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProgressNotification {
    pub progress_token: serde_json::Value,
    pub progress: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

pub type ProgressCallback = Arc<dyn Fn(McpProgressNotification) + Send + Sync>;
pub type NotificationListener = Arc<dyn Fn(Option<serde_json::Value>) + Send + Sync>;
pub type ErrorListener = Arc<dyn Fn(String) + Send + Sync>;
pub type CloseListener = Arc<dyn Fn() + Send + Sync>;
pub type RequestHandler = Arc<
    dyn Fn(
            Option<serde_json::Value>,
            tokio_util::sync::CancellationToken,
        ) -> futures::future::BoxFuture<'static, anyhow::Result<serde_json::Value>>
        + Send
        + Sync,
>;

#[derive(Clone, Default)]
pub struct McpRequestOptions {
    pub timeout: Option<Duration>,
    pub max_total_timeout: Option<Duration>,
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    pub on_progress: Option<ProgressCallback>,
}

impl McpRequestOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_max_total_timeout(mut self, max_total_timeout: Duration) -> Self {
        self.max_total_timeout = Some(max_total_timeout);
        self
    }

    pub fn with_cancel(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_progress(mut self, on_progress: ProgressCallback) -> Self {
        self.on_progress = Some(on_progress);
        self
    }
}

type PendingResponseSender = oneshot::Sender<Result<serde_json::Value, String>>;
type PendingRequestsMap = Arc<std::sync::Mutex<HashMap<String, PendingResponseSender>>>;
type ProgressSendersMap =
    Arc<std::sync::Mutex<HashMap<String, tokio::sync::mpsc::Sender<McpProgressNotification>>>>;
type IncomingTasksMap =
    Arc<std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>;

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

fn lock_std<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

const MAX_CONCURRENT_SERVER_REQUESTS: usize = 32;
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

#[cfg(test)]
const RESPONSE_FALLBACK_TIMEOUT: Duration = Duration::from_millis(100);
#[cfg(not(test))]
const RESPONSE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_FALLBACK_TASKS: usize = 32;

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

fn enqueue_response_with_timeout(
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

/// Asynchronous client for communicating with an MCP server over an `McpTransport`.
pub struct McpClient {
    transport: Arc<dyn McpTransport>,
    pending_requests: PendingRequestsMap,
    progress_senders: ProgressSendersMap,
    incoming_requests: Arc<std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>>,
    incoming_tasks: IncomingTasksMap,
    request_handlers: Arc<std::sync::Mutex<HashMap<String, RequestHandler>>>,
    notification_listeners: Arc<std::sync::Mutex<HashMap<String, Vec<NotificationListener>>>>,
    error_listeners: Arc<std::sync::Mutex<Vec<ErrorListener>>>,
    close_listeners: Arc<std::sync::Mutex<Vec<CloseListener>>>,
    is_closed: Arc<AtomicBool>,
    server_protocol_version: Arc<RwLock<Option<String>>>,
    server_info: Arc<RwLock<Option<serde_json::Value>>>,
    server_capabilities: Arc<RwLock<Option<serde_json::Value>>>,
    roots: Arc<Vec<McpRoot>>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    writer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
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
    /// Connects to an MCP server using the provided transport, negotiating protocol version
    /// and initializing the session.
    pub async fn connect(transport: Arc<dyn McpTransport>) -> anyhow::Result<Self> {
        Self::connect_with_roots(transport, Vec::new()).await
    }

    /// Connects to an MCP server providing client workspace roots and handling incoming roots/list requests.
    pub async fn connect_with_roots(
        transport: Arc<dyn McpTransport>,
        roots: Vec<McpRoot>,
    ) -> anyhow::Result<Self> {
        Self::connect_with_roots_and_timeout(transport, roots, Duration::from_secs(15)).await
    }

    /// Connects to an MCP server providing client workspace roots and an explicit handshake timeout.
    pub async fn connect_with_roots_and_timeout(
        transport: Arc<dyn McpTransport>,
        roots: Vec<McpRoot>,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let progress_senders = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let incoming_requests = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let incoming_tasks = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let request_handlers = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let notification_listeners = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let error_listeners = Arc::new(std::sync::Mutex::new(Vec::new()));
        let close_listeners = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let server_protocol_version = Arc::new(RwLock::new(None));
        let server_info = Arc::new(RwLock::new(None));
        let server_capabilities = Arc::new(RwLock::new(None));
        let roots_arc = Arc::new(roots);

        let client = Self {
            transport: transport.clone(),
            pending_requests: pending.clone(),
            progress_senders: progress_senders.clone(),
            incoming_requests: incoming_requests.clone(),
            incoming_tasks: incoming_tasks.clone(),
            request_handlers: request_handlers.clone(),
            notification_listeners: notification_listeners.clone(),
            error_listeners: error_listeners.clone(),
            close_listeners: close_listeners.clone(),
            is_closed: closed.clone(),
            server_protocol_version: server_protocol_version.clone(),
            server_info: server_info.clone(),
            server_capabilities: server_capabilities.clone(),
            roots: roots_arc.clone(),
            reader_task: Mutex::new(None),
            writer_task: Mutex::new(None),
        };

        // Dedicated writer task: the reader loop must never block on transport.send().
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<JsonRpcMessage>(256);
        let transport_writer = transport.clone();
        let closed_writer = closed.clone();
        let writer_handle = tokio::spawn(async move {
            while let Some(msg) = writer_rx.recv().await {
                if transport_writer.send(msg).await.is_err()
                    && closed_writer.load(Ordering::SeqCst)
                {
                    break;
                }
            }
        });
        *client.writer_task.lock().await = Some(writer_handle);

        // Start background reader task
        let transport_reader = transport.clone();
        let pending_reader = pending.clone();
        let progress_reader = progress_senders.clone();
        let incoming_reader = incoming_requests.clone();
        let incoming_tasks_reader = incoming_tasks.clone();
        let handlers_reader = request_handlers.clone();
        let notif_reader = notification_listeners.clone();
        let err_reader = error_listeners.clone();
        let close_reader = close_listeners.clone();
        let closed_reader = closed.clone();
        let roots_reader = roots_arc.clone();

        let incoming_permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_SERVER_REQUESTS));
        let response_fallback_permits =
            Arc::new(tokio::sync::Semaphore::new(MAX_RESPONSE_FALLBACK_TASKS));
        let reader_handle = tokio::spawn(async move {
            let mut last_transport_err: Option<String> = None;
            while let Some(msg_res) = transport_reader.recv().await {
                if msg_res.is_ok() {
                    last_transport_err = None;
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
        *client.reader_task.lock().await = Some(reader_handle);

        let handshake_res: anyhow::Result<()> = async {
            // Send initialize request
            let capabilities = if roots_arc.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::json!({
                    "roots": {
                        "listChanged": false
                    }
                })
            };

            let init_params = serde_json::json!({
                "protocolVersion": SUPPORTED_PROTOCOL_VERSIONS[0],
                "capabilities": capabilities,
                "clientInfo": {
                    "name": "mehh",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });

            let init_res = client
                .request_with_options(
                    "initialize",
                    Some(init_params),
                    McpRequestOptions {
                        timeout: Some(timeout),
                        ..Default::default()
                    },
                )
                .await?;

            let negotiated_version = init_res
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05")
                .to_string();

            if !SUPPORTED_PROTOCOL_VERSIONS.contains(&negotiated_version.as_str()) {
                anyhow::bail!(
                    "MCP server selected unsupported protocol version: {negotiated_version}"
                );
            }

            {
                let mut pv_guard = server_protocol_version.write().await;
                *pv_guard = Some(negotiated_version);
            }
            if let Some(s_info) = init_res.get("serverInfo") {
                let mut info_guard = server_info.write().await;
                *info_guard = Some(s_info.clone());
            }
            if let Some(s_caps) = init_res.get("capabilities") {
                let mut caps_guard = server_capabilities.write().await;
                *caps_guard = Some(s_caps.clone());
            }

            // Send notifications/initialized
            let notif = JsonRpcNotification::new("notifications/initialized", None);
            tokio::time::timeout(
                timeout,
                transport.send(JsonRpcMessage::Notification(notif)),
            )
            .await
            .map_err(|_| anyhow::anyhow!("Timed out sending notifications/initialized"))??;

            Ok(())
        }
        .await;

        if let Err(e) = handshake_res {
            let _ = client.close().await;
            return Err(e);
        }

        Ok(client)
    }

    /// Registers a listener for notifications of a specific method.
    pub fn on_notification(&self, method: &str, listener: NotificationListener) {
        let mut map = lock_std(&self.notification_listeners);
        map.entry(method.to_string()).or_default().push(listener);
    }

    /// Registers a listener for transport or protocol errors.
    pub fn on_error(&self, listener: ErrorListener) {
        let mut list = lock_std(&self.error_listeners);
        list.push(listener);
    }

    /// Registers a listener invoked when the connection closes.
    pub fn on_close(&self, listener: CloseListener) {
        let mut list = lock_std(&self.close_listeners);
        list.push(listener);
    }

    /// Registers a custom request handler for server-to-client requests.
    pub fn set_request_handler(&self, method: &str, handler: RequestHandler) {
        let mut map = lock_std(&self.request_handlers);
        map.insert(method.to_string(), handler);
    }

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
                                guard.notify_cancel = !matches!(method, "initialize");
                            }
                            Err(e) => {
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

    async fn paginate_cursor<T, F>(
        &self,
        method: &str,
        array_key: &str,
        mut parse_item: F,
    ) -> anyhow::Result<Vec<T>>
    where
        F: FnMut(&serde_json::Value) -> anyhow::Result<T>,
    {
        let mut all_items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();

        for _ in 0..1000 {
            let params = match &cursor {
                Some(c) => serde_json::json!({ "cursor": c }),
                None => serde_json::json!({}),
            };
            let res = self.request(method, Some(params), None).await?;
            if let Some(arr) = res.get(array_key).and_then(|v| v.as_array()) {
                for val in arr {
                    all_items.push(parse_item(val)?);
                }
            }
            cursor = res
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            match &cursor {
                None => break,
                Some(c) => {
                    if !seen_cursors.insert(c.clone()) {
                        anyhow::bail!("MCP {method} returned duplicate cursor: {c}");
                    }
                }
            }
        }
        if cursor.is_some() {
            anyhow::bail!("MCP {method} exceeded 1000 pages");
        }
        Ok(all_items)
    }

    /// Fetches the complete list of tools from the server, traversing paginated cursors.
    pub async fn list_tools(&self) -> anyhow::Result<Vec<McpToolInfo>> {
        self.paginate_cursor("tools/list", "tools", |v| {
            Ok(serde_json::from_value::<McpToolInfo>(v.clone())?)
        })
        .await
    }

    /// Calls a specific tool by name with arguments and options (timeout, cancel token, progress callback).
    pub async fn call_tool_with_options(
        &self,
        name: &str,
        arguments: serde_json::Value,
        options: McpRequestOptions,
    ) -> anyhow::Result<McpCallToolResult> {
        let params = serde_json::json!({
            "name": name,
            "arguments": arguments,
        });
        let res = self.request_with_options("tools/call", Some(params), options).await?;
        let call_res: McpCallToolResult = serde_json::from_value(res)?;
        Ok(call_res)
    }

    /// Calls a specific tool by name with arguments and optional timeout.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
        timeout: Option<Duration>,
    ) -> anyhow::Result<McpCallToolResult> {
        self.call_tool_with_options(
            name,
            arguments,
            McpRequestOptions {
                timeout,
                ..Default::default()
            },
        )
        .await
    }

    /// Fetches the complete list of resources from the server, traversing paginated cursors.
    pub async fn list_resources(&self) -> anyhow::Result<Vec<McpResourceInfo>> {
        self.paginate_cursor("resources/list", "resources", |v| {
            Ok(serde_json::from_value::<McpResourceInfo>(v.clone())?)
        })
        .await
    }

    /// Returns the roots configured for this client.
    pub fn roots(&self) -> &[McpRoot] {
        &self.roots
    }

    /// Sends a ping request to the MCP server.
    pub async fn ping(&self) -> anyhow::Result<()> {
        self.request("ping", None, None).await?;
        Ok(())
    }

    /// Closes the client and tears down the underlying transport.
    pub async fn close(&self) -> anyhow::Result<()> {
        // Set the closed flag and drain pending requests under the same lock used
        // by request_with_options, so no request can register after the drain.
        let was_closed = {
            let mut map = lock_std(&self.pending_requests);
            let was = self.is_closed.swap(true, Ordering::SeqCst);
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("MCP connection closed".to_string()));
            }
            lock_std(&self.progress_senders).clear();
            was
        };
        if let Some(handle) = self.reader_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
        // Cancel and drain all active incoming server-to-client request handlers.
        for (_, token) in lock_std(&self.incoming_requests).drain() {
            token.cancel();
        }
        let mut handler_handles: Vec<tokio::task::JoinHandle<()>> = lock_std(&self.incoming_tasks)
            .drain()
            .map(|(_, h)| h)
            .collect();
        if !handler_handles.is_empty() {
            let drain_fut = async {
                for handle in &mut handler_handles {
                    let _ = handle.await;
                }
            };
            if tokio::time::timeout(Duration::from_millis(500), drain_fut)
                .await
                .is_err()
            {
                for handle in handler_handles {
                    handle.abort();
                }
            }
        }
        if let Some(handle) = self.writer_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
        if !was_closed {
            let listeners = {
                let list = lock_std(&self.close_listeners);
                list.clone()
            };
            for listener in listeners {
                listener();
            }
        }
        self.transport.close().await
    }

    /// Returns a copy of the active incoming request cancellation tokens.
    pub fn incoming_cancellation_tokens(&self) -> HashMap<String, tokio_util::sync::CancellationToken> {
        let map = lock_std(&self.incoming_requests);
        map.clone()
    }

    /// Returns whether the client connection is closed.
    pub fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::SeqCst)
    }

    /// Returns the negotiated protocol version, if initialized.
    pub async fn negotiated_protocol_version(&self) -> Option<String> {
        self.server_protocol_version.read().await.clone()
    }

    /// Returns the server information negotiated during initialization, if available.
    pub async fn server_info(&self) -> Option<serde_json::Value> {
        self.server_info.read().await.clone()
    }

    /// Returns the server capabilities negotiated during initialization, if available.
    pub async fn server_capabilities(&self) -> Option<serde_json::Value> {
        self.server_capabilities.read().await.clone()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        // Stop background tasks even when callers forget close(). Aborting the
        // writer task drops its transport Arc, which terminates stdio children.
        let was_closed = self.is_closed.swap(true, Ordering::SeqCst);
        for (_, token) in lock_std(&self.incoming_requests).drain() {
            token.cancel();
        }
        for (_, handle) in lock_std(&self.incoming_tasks).drain() {
            handle.abort();
        }
        if let Ok(mut guard) = self.reader_task.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        if let Ok(mut guard) = self.writer_task.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        // Aborting the tasks alone does not tear down the stdio child process
        // or cleanup its temporary sandbox directory. Best-effort close on the
        // runtime if available; skip it otherwise so Drop never panics at shutdown.
        if !was_closed {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let transport = self.transport.clone();
                runtime.spawn(async move {
                    let _ = transport.close().await;
                });
            }
        }
    }
}

#[cfg(test)]
mod client_tests {
    use super::*;
    use async_trait::async_trait;

    struct SlowSendTransport {
        closed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl McpTransport for SlowSendTransport {
        async fn send(&self, _msg: JsonRpcMessage) -> anyhow::Result<()> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        }

        async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            None
        }

        async fn close(&self) -> anyhow::Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_request_timeout_covers_send_phase() {
        let closed = Arc::new(AtomicBool::new(false));
        let client = McpClient {
            transport: Arc::new(SlowSendTransport {
                closed: closed.clone(),
            }),
            pending_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            progress_senders: Arc::new(std::sync::Mutex::new(HashMap::new())),
            incoming_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            incoming_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            request_handlers: Arc::new(std::sync::Mutex::new(HashMap::new())),
            notification_listeners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            error_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
            close_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
            is_closed: Arc::new(AtomicBool::new(false)),
            server_protocol_version: Arc::new(RwLock::new(None)),
            server_info: Arc::new(RwLock::new(None)),
            server_capabilities: Arc::new(RwLock::new(None)),
            roots: Arc::new(Vec::new()),
            reader_task: Mutex::new(None),
            writer_task: Mutex::new(None),
        };

        let start = std::time::Instant::now();
        let err = client
            .request("tools/list", None, Some(Duration::from_millis(50)))
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(err.to_string().contains("timed out"));
        assert!(lock_std(&client.pending_requests).is_empty());
    }

    struct FailingInitTransport {
        closed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl McpTransport for FailingInitTransport {
        async fn send(&self, _msg: JsonRpcMessage) -> anyhow::Result<()> {
            anyhow::bail!("mock send failure")
        }

        async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            None
        }

        async fn close(&self) -> anyhow::Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_connect_failure_closes_transport() {
        let closed = Arc::new(AtomicBool::new(false));
        let transport = Arc::new(FailingInitTransport {
            closed: closed.clone(),
        });
        let res = McpClient::connect(transport).await;
        assert!(res.is_err());
        assert!(closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancelled_request_sends_notifications_cancelled() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let server_task = tokio::spawn({
            let server_transport = server_transport.clone();
            async move {
                // Handshake: receive initialize, send response
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    assert_eq!(req.method, "initialize");
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "test-server", "version": "1.0.0" }
                        }),
                    );
                    server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
                }
                // Receive notifications/initialized
                let _ = server_transport.recv().await;

                // Receive tool call
                let mut cancelled_received = false;
                while let Some(Ok(msg)) = server_transport.recv().await {
                    if let JsonRpcMessage::Notification(notif) = msg {
                        if notif.method == "notifications/cancelled" {
                            let params = notif.params.expect("params on cancelled");
                            assert!(params.get("requestId").is_some());
                            cancelled_received = true;
                            break;
                        }
                    }
                }
                assert!(cancelled_received);
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_clone.cancel();
        });

        let res = client
            .call_tool_with_options(
                "slow_tool",
                serde_json::json!({}),
                McpRequestOptions::new().with_cancel(cancel),
            )
            .await;

        assert!(res.is_err());
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_on_initialize_does_not_send_cancelled_notification() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let server_task = tokio::spawn({
            let server_transport = server_transport.clone();
            async move {
                // Server does not respond to initialize
                let _ = server_transport.recv().await;
                // Wait to ensure no notifications/cancelled is sent
                let timeout_res = tokio::time::timeout(Duration::from_millis(150), server_transport.recv()).await;
                if let Ok(Some(Ok(JsonRpcMessage::Notification(notif)))) = timeout_res {
                    assert_ne!(notif.method, "notifications/cancelled");
                }
            }
        });

        let client = McpClient {
            transport: client_transport.clone(),
            pending_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            progress_senders: Arc::new(std::sync::Mutex::new(HashMap::new())),
            incoming_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            incoming_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            request_handlers: Arc::new(std::sync::Mutex::new(HashMap::new())),
            notification_listeners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            error_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
            close_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
            is_closed: Arc::new(AtomicBool::new(false)),
            server_protocol_version: Arc::new(RwLock::new(None)),
            server_info: Arc::new(RwLock::new(None)),
            server_capabilities: Arc::new(RwLock::new(None)),
            roots: Arc::new(Vec::new()),
            reader_task: Mutex::new(None),
            writer_task: Mutex::new(None),
        };

        let err = client
            .request_with_options(
                "initialize",
                Some(serde_json::json!({})),
                McpRequestOptions::new().with_timeout(Duration::from_millis(50)),
            )
            .await;
        assert!(err.is_err());
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn incoming_notifications_cancelled_triggers_server_request_token() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        tokio::spawn({
            let server_transport = server_transport.clone();
            async move {
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "test-server", "version": "1.0.0" }
                        }),
                    );
                    server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
                }
                let _ = server_transport.recv().await;

                // Send request from server to client
                let req_msg = JsonRpcMessage::Request(JsonRpcRequest::new(
                    serde_json::json!(42),
                    "custom/long_op",
                    None,
                ));
                server_transport.send(req_msg).await.unwrap();

                tokio::time::sleep(Duration::from_millis(20)).await;

                // Send cancellation
                let cancel_msg = JsonRpcMessage::Notification(JsonRpcNotification::new(
                    "notifications/cancelled",
                    Some(serde_json::json!({ "requestId": 42 })),
                ));
                server_transport.send(cancel_msg).await.unwrap();
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let cancelled_flag = Arc::new(AtomicBool::new(false));
        let flag_clone = cancelled_flag.clone();

        client.set_request_handler(
            "custom/long_op",
            Arc::new(move |_params, token| {
                let flag = flag_clone.clone();
                Box::pin(async move {
                    token.cancelled().await;
                    flag.store(true, Ordering::SeqCst);
                    Ok(serde_json::json!({ "status": "aborted" }))
                })
            }),
        );

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(cancelled_flag.load(Ordering::SeqCst));
        let _ = client.close().await;
    }

    #[tokio::test]
    async fn progress_notification_renews_timeout_and_invokes_callback() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        tokio::spawn({
            let server_transport = server_transport.clone();
            async move {
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "test-server", "version": "1.0.0" }
                        }),
                    );
                    server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
                }
                let _ = server_transport.recv().await;

                // Receive tool call
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    let token = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("_meta"))
                        .and_then(|m| m.get("progressToken"))
                        .cloned()
                        .expect("progressToken present");

                    // Progress 1 at 100ms
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let p1 = JsonRpcNotification::new(
                        "notifications/progress",
                        Some(serde_json::json!({
                            "progressToken": token,
                            "progress": 1.0,
                            "total": 2.0,
                            "message": "halfway"
                        })),
                    );
                    server_transport.send(JsonRpcMessage::Notification(p1)).await.unwrap();

                    // Progress 2 at 200ms (100ms later)
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let p2 = JsonRpcNotification::new(
                        "notifications/progress",
                        Some(serde_json::json!({
                            "progressToken": token,
                            "progress": 2.0,
                            "total": 2.0,
                            "message": "done"
                        })),
                    );
                    server_transport.send(JsonRpcMessage::Notification(p2)).await.unwrap();

                    // Complete at 300ms (100ms later)
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "content": [{ "type": "text", "text": "success" }]
                        }),
                    );
                    server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
                }
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let progress_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_clone = progress_count.clone();

        let progress_cb = Arc::new(move |p: McpProgressNotification| {
            count_clone.fetch_add(1, Ordering::SeqCst);
            assert_eq!(p.total, Some(2.0));
        });

        // Timeout is 250ms, but total duration is 300ms. Without renewal it would fail!
        let start = std::time::Instant::now();
        let res = client
            .call_tool_with_options(
                "long_tool",
                serde_json::json!({}),
                McpRequestOptions::new()
                    .with_timeout(Duration::from_millis(250))
                    .with_progress(progress_cb),
            )
            .await
            .expect("should succeed because timeout is renewed");

        assert!(start.elapsed() >= Duration::from_millis(280));
        assert_eq!(progress_count.load(Ordering::SeqCst), 2);
        assert_eq!(res.content.len(), 1);
        let _ = client.close().await;
    }

    #[tokio::test]
    async fn dynamic_notification_and_request_handler_registries_fire() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        tokio::spawn({
            let server_transport = server_transport.clone();
            async move {
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "test-server", "version": "1.0.0" }
                        }),
                    );
                    server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
                }
                let _ = server_transport.recv().await;

                // Send notification
                server_transport
                    .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                        "notifications/custom_event",
                        Some(serde_json::json!({ "key": "value" })),
                    )))
                    .await
                    .unwrap();

                // Send request
                server_transport
                    .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                        serde_json::json!(99),
                        "custom/add",
                        Some(serde_json::json!({ "a": 5, "b": 10 })),
                    )))
                    .await
                    .unwrap();

                // Receive response to custom/add
                if let Some(Ok(JsonRpcMessage::Response(resp))) = server_transport.recv().await {
                    assert_eq!(resp.result, Some(serde_json::json!({ "sum": 15 })));
                }
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();

        let notif_received = Arc::new(AtomicBool::new(false));
        let notif_clone = notif_received.clone();
        client.on_notification(
            "notifications/custom_event",
            Arc::new(move |params| {
                if let Some(p) = params {
                    if p.get("key") == Some(&serde_json::json!("value")) {
                        notif_clone.store(true, Ordering::SeqCst);
                    }
                }
            }),
        );

        client.set_request_handler(
            "custom/add",
            Arc::new(|params, _cancel| {
                Box::pin(async move {
                    let p = params.unwrap_or_default();
                    let a = p.get("a").and_then(|v| v.as_i64()).unwrap_or(0);
                    let b = p.get("b").and_then(|v| v.as_i64()).unwrap_or(0);
                    Ok(serde_json::json!({ "sum": a + b }))
                })
            }),
        );

        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_clone = closed_flag.clone();
        client.on_close(Arc::new(move || {
            closed_clone.store(true, Ordering::SeqCst);
        }));

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(notif_received.load(Ordering::SeqCst));

        client.close().await.unwrap();
        assert!(closed_flag.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_server_error_does_not_send_cancelled_notification() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let server_task = tokio::spawn(async move {
            // Handshake
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                assert_eq!(req.method, "initialize");
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": { "name": "err_server", "version": "1.0" }
                    }),
                );
                server_transport
                    .send(JsonRpcMessage::Response(resp))
                    .await
                    .unwrap();
            }
            if let Some(Ok(JsonRpcMessage::Notification(notif))) = server_transport.recv().await {
                assert_eq!(notif.method, "notifications/initialized");
            }

            // Next request: respond with JSON-RPC error
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                assert_eq!(req.method, "tools/call");
                let err_resp = JsonRpcResponse::error(
                    req.id,
                    -32602,
                    "Invalid tool params",
                    None,
                );
                server_transport
                    .send(JsonRpcMessage::Response(err_resp))
                    .await
                    .unwrap();
            }

            // Verify no notifications/cancelled arrives
            let mut got_cancelled = false;
            let check_deadline = tokio::time::Instant::now() + Duration::from_millis(100);
            while tokio::time::Instant::now() < check_deadline {
                if let Ok(Some(Ok(JsonRpcMessage::Notification(n)))) =
                    tokio::time::timeout(Duration::from_millis(20), server_transport.recv()).await
                {
                    if n.method == "notifications/cancelled" {
                        got_cancelled = true;
                        break;
                    }
                }
            }
            assert!(!got_cancelled, "Must not send notifications/cancelled on server error");
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let res = client.call_tool("calc", serde_json::json!({}), None).await;
        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("Invalid tool params"));

        server_task.await.unwrap();
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_transport_error_does_not_fail_pending_requests() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let server_task = tokio::spawn(async move {
            // Handshake
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                assert_eq!(req.method, "initialize");
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "serverInfo": { "name": "test-srv", "version": "1.0" },
                        "capabilities": {}
                    }),
                );
                server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            if let Some(Ok(JsonRpcMessage::Notification(n))) = server_transport.recv().await {
                assert_eq!(n.method, "notifications/initialized");
            }

            // Receive call_tool request
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                assert_eq!(req.method, "tools/call");
                // Delay response slightly
                tokio::time::sleep(Duration::from_millis(50)).await;
                let ok_resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "content": [{ "type": "text", "text": "success_after_stray_error" }]
                    }),
                );
                server_transport.send(JsonRpcMessage::Response(ok_resp)).await.unwrap();
            }
        });

        let client = McpClient::connect(client_transport.clone()).await.unwrap();

        let client_ref = Arc::new(client);
        let client_clone = client_ref.clone();

        let call_handle = tokio::spawn(async move {
            client_clone.call_tool("delayed_op", serde_json::json!({}), None).await
        });

        // Wait for request to be in flight
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Transport error arrives (e.g. invalid framing or stray warning from server)
        // Simulate by sending an error through the transport's channel / error listener
        // Note: For in-memory transport or general transports, a non-fatal error must not abort pending requests.
        // We trigger error listener directly or simulate a transport error.
        let reported_errors = Arc::new(std::sync::Mutex::new(Vec::new()));
        let errs_clone = reported_errors.clone();
        client_ref.on_error(Arc::new(move |err| {
            errs_clone.lock().unwrap().push(err);
        }));

        // Trigger error handler
        {
            let listeners = client_ref.error_listeners.lock().unwrap().clone();
            for l in listeners {
                l("Simulated stray transport warning".to_string());
            }
        }

        let res = call_handle.await.unwrap();
        assert!(res.is_ok(), "Pending request must succeed despite transport errors: {:?}", res.err());
        let val = res.unwrap();
        assert_eq!(val.content.len(), 1);

        server_task.await.unwrap();
        client_ref.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_mcp_error_includes_data_payload() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let server_task = tokio::spawn(async move {
            // Handshake
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "serverInfo": { "name": "test-srv", "version": "1.0" },
                        "capabilities": {}
                    }),
                );
                server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            let _ = server_transport.recv().await; // initialized

            // Request with error and data
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let err_resp = JsonRpcResponse::error(
                    req.id,
                    -32001,
                    "Access denied",
                    Some(serde_json::json!({ "reason": "token_expired_123" })),
                );
                server_transport.send(JsonRpcMessage::Response(err_resp)).await.unwrap();
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let res = client.call_tool("check_auth", serde_json::json!({}), None).await;
        assert!(res.is_err());
        let err_str = res.unwrap_err().to_string();
        assert!(err_str.contains("Access denied"));
        assert!(err_str.contains("token_expired_123"), "Error must include data payload: {err_str}");

        server_task.await.unwrap();
        client.close().await.unwrap();
    }

    #[test]
    fn test_content_block_accepts_spec_mime_type() {
        let image: McpContentBlock = serde_json::from_value(serde_json::json!({
            "type": "image",
            "data": "AQID",
            "mimeType": "image/png"
        }))
        .expect("spec-compliant image block must deserialize");
        match image {
            McpContentBlock::Image { mime_type, .. } => assert_eq!(mime_type, "image/png"),
            _ => panic!("expected image block"),
        }

        let link: McpContentBlock = serde_json::from_value(serde_json::json!({
            "type": "resource_link",
            "uri": "file:///docs/readme.md",
            "name": "readme",
            "mimeType": "text/markdown"
        }))
        .unwrap();
        match link {
            McpContentBlock::ResourceLink { mime_type, .. } => {
                assert_eq!(mime_type.as_deref(), Some("text/markdown"));
            }
            _ => panic!("expected resource link block"),
        }
    }

    #[tokio::test]
    async fn test_dropped_request_future_cleans_pending_entries() {
        let client = McpClient {
            transport: Arc::new(SlowSendTransport {
                closed: Arc::new(AtomicBool::new(false)),
            }),
            pending_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            progress_senders: Arc::new(std::sync::Mutex::new(HashMap::new())),
            incoming_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            incoming_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            request_handlers: Arc::new(std::sync::Mutex::new(HashMap::new())),
            notification_listeners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            error_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
            close_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
            is_closed: Arc::new(AtomicBool::new(false)),
            server_protocol_version: Arc::new(RwLock::new(None)),
            server_info: Arc::new(RwLock::new(None)),
            server_capabilities: Arc::new(RwLock::new(None)),
            roots: Arc::new(Vec::new()),
            reader_task: Mutex::new(None),
            writer_task: Mutex::new(None),
        };
        let pending = client.pending_requests.clone();
        let progress = client.progress_senders.clone();
        {
            let fut = client.request_with_options(
                "tools/list",
                None,
                McpRequestOptions::new().with_progress(Arc::new(|_| {})),
            );
            let _ = tokio::time::timeout(Duration::from_millis(20), fut).await;
        }
        assert!(lock_std(&pending).is_empty(), "pending entry must be removed on future drop");
        assert!(lock_std(&progress).is_empty(), "progress entry must be removed on future drop");
    }

    #[tokio::test]
    async fn max_total_timeout_terminates_despite_continuous_progress() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            let _ = server_transport.recv().await; // notifications/initialized

            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let token = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("_meta"))
                    .and_then(|m| m.get("progressToken"))
                    .cloned()
                    .expect("progressToken");

                // Continuously emit progress every 20ms, never sending a final response.
                for i in 1..=25 {
                    let p = JsonRpcNotification::new(
                        "notifications/progress",
                        Some(serde_json::json!({
                            "progressToken": token,
                            "progress": i as f64,
                            "total": 100.0
                        })),
                    );
                    if server_transport.send(JsonRpcMessage::Notification(p)).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let start = std::time::Instant::now();
        let err = client
            .call_tool_with_options(
                "endless_tool",
                serde_json::json!({}),
                McpRequestOptions::new()
                    .with_timeout(Duration::from_millis(120))
                    .with_max_total_timeout(Duration::from_millis(180))
                    .with_progress(Arc::new(|_| {})),
            )
            .await
            .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "request must terminate near max_total_timeout"
        );
        assert!(
            err.to_string().contains("max total duration"),
            "expected max total duration timeout, got: {err}"
        );
        client.close().await.unwrap();
        srv.abort();
    }

    #[tokio::test]
    async fn close_cancels_and_drains_incoming_handlers_and_drop_is_idempotent() {
        use std::sync::atomic::AtomicUsize;

        struct CountCloseTransport {
            inner: crate::transport::InMemoryTransport,
            close_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl McpTransport for CountCloseTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                self.inner.send(msg).await
            }
            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
                self.inner.recv().await
            }
            async fn close(&self) -> anyhow::Result<()> {
                self.close_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.close().await
            }
        }

        let (client_inner, server_transport) = crate::transport::InMemoryTransport::pair();
        let close_calls = Arc::new(AtomicUsize::new(0));
        let client_transport = Arc::new(CountCloseTransport {
            inner: client_inner,
            close_calls: close_calls.clone(),
        });

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            let _ = server_transport.recv().await; // notifications/initialized

            server_transport
                .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                    serde_json::json!(77),
                    "custom/wait_shutdown",
                    None,
                )))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        let handler_cancelled = Arc::new(AtomicBool::new(false));
        let handler_finished = Arc::new(AtomicBool::new(false));
        let hc = handler_cancelled.clone();
        let hf = handler_finished.clone();
        client.set_request_handler(
            "custom/wait_shutdown",
            Arc::new(move |_params, cancel| {
                let hc = hc.clone();
                let hf = hf.clone();
                Box::pin(async move {
                    cancel.cancelled().await;
                    hc.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    hf.store(true, Ordering::SeqCst);
                    Ok(serde_json::json!({}))
                })
            }),
        );

        // Wait for handler to start and register in incoming_requests.
        for _ in 0..50 {
            if !client.incoming_cancellation_tokens().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!client.incoming_cancellation_tokens().is_empty());

        client.close().await.unwrap();
        assert!(handler_cancelled.load(Ordering::SeqCst), "close() must cancel incoming handlers");
        assert!(handler_finished.load(Ordering::SeqCst), "close() must drain incoming handlers");
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);

        drop(client);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            close_calls.load(Ordering::SeqCst),
            1,
            "Drop after close() must be idempotent and not call transport.close() again"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn duplicate_inflight_server_request_id_is_rejected_without_orphaning_first() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);
        let srv_transport = server_transport.clone();

        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel::<()>();
        let first_started = Arc::new(Mutex::new(Some(first_started_tx)));
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let release_first = Arc::new(tokio::sync::Mutex::new(Some(release_first_rx)));

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = srv_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                srv_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            let _ = srv_transport.recv().await; // notifications/initialized
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        srv.await.unwrap();

        let started_cb = first_started.clone();
        let release_cb = release_first.clone();
        client.set_request_handler(
            "custom/slow",
            Arc::new(move |_params, _cancel| {
                let started_cb = started_cb.clone();
                let release_cb = release_cb.clone();
                Box::pin(async move {
                    if let Some(tx) = started_cb.lock().await.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_cb.lock().await.take() {
                        let _ = rx.await;
                    }
                    Ok(serde_json::json!({ "from": "first" }))
                })
            }),
        );

        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(99),
                "custom/slow",
                None,
            )))
            .await
            .unwrap();
        first_started_rx.await.unwrap();

        // Send a duplicate request with the exact same in-flight ID.
        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(99),
                "custom/slow",
                None,
            )))
            .await
            .unwrap();

        let dup_reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
            .await
            .expect("expected immediate -32600 error for duplicate ID")
            .unwrap()
            .unwrap();
        match dup_reply {
            JsonRpcMessage::Response(r) => {
                assert_eq!(r.id, serde_json::json!(99));
                let err = r.error.expect("duplicate request must return error");
                assert_eq!(err.code, -32600);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // First handler must still be alive and complete cleanly.
        let _ = release_first_tx.send(());
        let first_reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
            .await
            .expect("expected first handler response")
            .unwrap()
            .unwrap();
        match first_reply {
            JsonRpcMessage::Response(r) => {
                assert_eq!(r.id, serde_json::json!(99));
                assert_eq!(r.result, Some(serde_json::json!({ "from": "first" })));
            }
            other => panic!("expected Response, got {other:?}"),
        }

        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_inflight_server_request_id_cannot_be_reused_until_handler_exits() {
        use std::sync::atomic::AtomicUsize;

        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);
        let srv_transport = server_transport.clone();

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = srv_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                srv_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            let _ = srv_transport.recv().await; // notifications/initialized
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        srv.await.unwrap();

        let call_count = Arc::new(AtomicUsize::new(0));
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel::<()>();
        let first_started = Arc::new(Mutex::new(Some(first_started_tx)));
        let (first_cancelled_tx, first_cancelled_rx) = tokio::sync::oneshot::channel::<()>();
        let first_cancelled = Arc::new(Mutex::new(Some(first_cancelled_tx)));
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let release_first = Arc::new(Mutex::new(Some(release_first_rx)));
        let (second_started_tx, second_started_rx) = tokio::sync::oneshot::channel::<()>();
        let second_started = Arc::new(Mutex::new(Some(second_started_tx)));
        let second_cancelled = Arc::new(AtomicBool::new(false));
        let second_cancelled_cb = second_cancelled.clone();

        client.set_request_handler(
            "custom/cancellable",
            Arc::new(move |_params, cancel| {
                let call_count = call_count.clone();
                let first_started = first_started.clone();
                let first_cancelled = first_cancelled.clone();
                let release_first = release_first.clone();
                let second_started = second_started.clone();
                let second_cancelled_cb = second_cancelled_cb.clone();
                Box::pin(async move {
                    if call_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        if let Some(tx) = first_started.lock().await.take() {
                            let _ = tx.send(());
                        }
                        cancel.cancelled().await;
                        if let Some(tx) = first_cancelled.lock().await.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_first.lock().await.take() {
                            let _ = rx.await;
                        }
                        Ok(serde_json::json!({ "call": 1 }))
                    } else {
                        if let Some(tx) = second_started.lock().await.take() {
                            let _ = tx.send(());
                        }
                        cancel.cancelled().await;
                        second_cancelled_cb.store(true, Ordering::SeqCst);
                        Ok(serde_json::json!({ "call": 2 }))
                    }
                })
            }),
        );

        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(55),
                "custom/cancellable",
                None,
            )))
            .await
            .unwrap();
        first_started_rx.await.unwrap();

        // Cancel handler 1 while it is still running.
        server_transport
            .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "notifications/cancelled",
                Some(serde_json::json!({ "requestId": 55 })),
            )))
            .await
            .unwrap();
        first_cancelled_rx.await.unwrap();

        // Reusing request ID 55 while handler 1 has not exited yet must be rejected.
        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(55),
                "custom/cancellable",
                None,
            )))
            .await
            .unwrap();
        let dup_reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
            .await
            .expect("expected immediate -32600 for cancelled-but-still-running ID")
            .unwrap()
            .unwrap();
        match dup_reply {
            JsonRpcMessage::Response(r) => {
                assert_eq!(r.id, serde_json::json!(55));
                assert_eq!(r.error.expect("duplicate error").code, -32600);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // Let handler 1 finish and clean up.
        let _ = release_first_tx.send(());
        let first_reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
            .await
            .expect("expected handler 1 response")
            .unwrap()
            .unwrap();
        match first_reply {
            JsonRpcMessage::Response(r) => {
                assert_eq!(r.id, serde_json::json!(55));
                assert_eq!(r.result, Some(serde_json::json!({ "call": 1 })));
            }
            other => panic!("expected Response, got {other:?}"),
        }

        for _ in 0..50 {
            if client.incoming_cancellation_tokens().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(client.incoming_cancellation_tokens().is_empty());

        // Now ID 55 can be reused for handler 2 with intact cancellation/cleanup.
        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(55),
                "custom/cancellable",
                None,
            )))
            .await
            .unwrap();
        second_started_rx.await.unwrap();
        assert!(!client.incoming_cancellation_tokens().is_empty());

        server_transport
            .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "notifications/cancelled",
                Some(serde_json::json!({ "requestId": 55 })),
            )))
            .await
            .unwrap();
        let second_reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
            .await
            .expect("expected handler 2 response")
            .unwrap()
            .unwrap();
        match second_reply {
            JsonRpcMessage::Response(r) => {
                assert_eq!(r.id, serde_json::json!(55));
                assert_eq!(r.result, Some(serde_json::json!({ "call": 2 })));
            }
            other => panic!("expected Response, got {other:?}"),
        }
        assert!(second_cancelled.load(Ordering::SeqCst));
        assert!(client.incoming_cancellation_tokens().is_empty());

        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn panicking_server_request_handler_cleans_up_request_id() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let client_transport = Arc::new(client_transport);
        let server_transport = Arc::new(server_transport);
        let srv_transport = server_transport.clone();

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = srv_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                srv_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
            }
            let _ = srv_transport.recv().await; // notifications/initialized
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        srv.await.unwrap();

        let should_panic = Arc::new(AtomicBool::new(true));
        let panic_entered = Arc::new(tokio::sync::Notify::new());
        let panic_entered_cb = panic_entered.clone();
        client.set_request_handler(
            "custom/panic_once",
            Arc::new(move |_params, _cancel| {
                let should_panic = should_panic.clone();
                let panic_entered_cb = panic_entered_cb.clone();
                Box::pin(async move {
                    if should_panic.swap(false, Ordering::SeqCst) {
                        panic_entered_cb.notify_one();
                        panic!("intentional handler panic");
                    }
                    Ok(serde_json::json!({ "recovered": true }))
                })
            }),
        );

        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(77),
                "custom/panic_once",
                None,
            )))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), panic_entered.notified())
            .await
            .expect("first handler invocation must run and panic");

        let mut cleaned_up = false;
        for _ in 0..200 {
            if client.incoming_cancellation_tokens().is_empty() {
                cleaned_up = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            cleaned_up,
            "panicking handler must clean up request ID via Drop guard"
        );

        server_transport
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                serde_json::json!(77),
                "custom/panic_once",
                None,
            )))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
            .await
            .expect("expected subsequent request with same ID to run")
            .unwrap()
            .unwrap();
        match reply {
            JsonRpcMessage::Response(r) => {
                assert_eq!(r.id, serde_json::json!(77));
                assert_eq!(r.result, Some(serde_json::json!({ "recovered": true })));
            }
            other => panic!("expected Response, got {other:?}"),
        }

        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn i20_writer_task_survives_transient_send_error() {
        use std::sync::atomic::AtomicUsize;

        struct FlakyResponseTransport {
            inner: crate::transport::InMemoryTransport,
            response_send_attempts: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl McpTransport for FlakyResponseTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                if matches!(msg, JsonRpcMessage::Response(_)) {
                    let n = self.response_send_attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        anyhow::bail!("transient send failure on first response");
                    }
                }
                self.inner.send(msg).await
            }

            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
                self.inner.recv().await
            }

            async fn close(&self) -> anyhow::Result<()> {
                self.inner.close().await
            }
        }

        let (client_inner, server_transport) = crate::transport::InMemoryTransport::pair();
        let attempts = Arc::new(AtomicUsize::new(0));
        let client_transport = Arc::new(FlakyResponseTransport {
            inner: client_inner,
            response_send_attempts: attempts.clone(),
        });

        let srv = tokio::spawn({
            let server_transport = server_transport;
            async move {
                if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "test-server", "version": "1.0.0" }
                        }),
                    );
                    server_transport
                        .send(JsonRpcMessage::Response(resp))
                        .await
                        .unwrap();
                }
                let _ = server_transport.recv().await; // notifications/initialized

                // Ping 1: client writer will fail transiently.
                server_transport
                    .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                        serde_json::json!(101),
                        "ping",
                        None,
                    )))
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;

                // Ping 2: writer task must still be alive and deliver this response!
                server_transport
                    .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                        serde_json::json!(102),
                        "ping",
                        None,
                    )))
                    .await
                    .unwrap();

                let reply = tokio::time::timeout(Duration::from_secs(2), server_transport.recv())
                    .await
                    .expect("writer task must stay alive after transient error")
                    .unwrap()
                    .unwrap();
                match reply {
                    JsonRpcMessage::Response(r) => assert_eq!(r.id, serde_json::json!(102)),
                    other => panic!("expected Response for 102, got {other:?}"),
                }
            }
        });

        let client = McpClient::connect(client_transport).await.unwrap();
        srv.await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn c9_connect_with_roots_and_timeout_enforces_custom_timeout() {
        let closed = Arc::new(AtomicBool::new(false));
        let transport = Arc::new(SlowSendTransport {
            closed: closed.clone(),
        });
        let start = std::time::Instant::now();
        let err = McpClient::connect_with_roots_and_timeout(
            transport,
            Vec::new(),
            Duration::from_millis(60),
        )
        .await
        .err()
        .expect("connect must time out at custom timeout");
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(err.to_string().contains("timed out"));
        assert!(closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn detached_cancel_notification_times_out_and_releases_transport() {
        struct WedgedCancelTransport {
            inner: crate::transport::InMemoryTransport,
        }

        #[async_trait::async_trait]
        impl McpTransport for WedgedCancelTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                if matches!(
                    &msg,
                    JsonRpcMessage::Notification(n) if n.method == "notifications/cancelled"
                ) {
                    return std::future::pending().await;
                }
                self.inner.send(msg).await
            }

            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
                self.inner.recv().await
            }

            async fn close(&self) -> anyhow::Result<()> {
                self.inner.close().await
            }
        }

        let (client_inner, server_tr) = crate::transport::InMemoryTransport::pair();
        let transport = Arc::new(WedgedCancelTransport { inner: client_inner });
        let weak = Arc::downgrade(&transport);

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_tr.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
            }
            let _ = server_tr.recv().await; // notifications/initialized
            let _ = server_tr.recv().await; // slow_op_1
            let _ = server_tr.recv().await; // slow_op_2
            std::future::pending::<()>().await;
        });

        let client = McpClient::connect(transport).await.unwrap();

        // 1. Explicit cancellation path in request_with_options
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_trigger.cancel();
        });
        let err = client
            .request_with_options(
                "slow_op_1",
                None,
                McpRequestOptions::new().with_cancel(cancel),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));

        // 2. Dropped future path via PendingRequestGuard::drop
        {
            let fut = client.request("slow_op_2", None, Some(Duration::from_secs(30)));
            tokio::pin!(fut);
            let _ = tokio::time::timeout(Duration::from_millis(10), &mut fut).await;
        }

        client.close().await.unwrap();
        drop(client);
        srv.abort();

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            weak.strong_count(),
            0,
            "detached cancel notifications must time out and release Arc<dyn McpTransport>"
        );
    }

    #[tokio::test]
    async fn close_drains_progress_senders_and_awaits_writer_task() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0.0" }
                    }),
                );
                let _ = server_transport.send(JsonRpcMessage::Response(resp)).await;
            }
            let _ = server_transport.recv().await;
            std::future::pending::<()>().await;
        });

        let client = McpClient::connect(Arc::new(client_transport)).await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        client
            .progress_senders
            .lock()
            .unwrap()
            .insert("req-1".to_string(), tx);

        client.close().await.unwrap();

        assert!(
            client.progress_senders.lock().unwrap().is_empty(),
            "close() must drain progress_senders"
        );
        assert!(
            rx.recv().await.is_none(),
            "draining progress_senders must close progress receivers"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn max_total_timeout_emits_max_total_timeout_cancel_reason() {
        let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
        let srv_tr = Arc::new(server_transport);
        let cancel_reasons: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reasons_srv = cancel_reasons.clone();
        let srv = tokio::spawn(async move {
            while let Some(Ok(msg)) = srv_tr.recv().await {
                match msg {
                    JsonRpcMessage::Request(req) if req.method == "initialize" => {
                        let resp = JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "serverInfo": { "name": "test-server", "version": "1.0.0" }
                            }),
                        );
                        let _ = srv_tr.send(JsonRpcMessage::Response(resp)).await;
                    }
                    JsonRpcMessage::Request(req) if req.method == "slow_op" => {
                        if let Some(tok) = req
                            .params
                            .as_ref()
                            .and_then(|p| p.get("_meta"))
                            .and_then(|m| m.get("progressToken"))
                            .cloned()
                        {
                            let st = srv_tr.clone();
                            tokio::spawn(async move {
                                for i in 1..=5 {
                                    tokio::time::sleep(Duration::from_millis(15)).await;
                                    let notif = JsonRpcNotification::new(
                                        "notifications/progress",
                                        Some(serde_json::json!({
                                            "progressToken": tok,
                                            "progress": i,
                                            "total": 5
                                        })),
                                    );
                                    if st.send(JsonRpcMessage::Notification(notif)).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                    }
                    JsonRpcMessage::Notification(n) if n.method == "notifications/cancelled" => {
                        if let Some(r) = n
                            .params
                            .as_ref()
                            .and_then(|p| p.get("reason"))
                            .and_then(|v| v.as_str())
                        {
                            reasons_srv.lock().unwrap().push(r.to_string());
                        }
                    }
                    _ => {}
                }
            }
        });

        let client = McpClient::connect(Arc::new(client_transport)).await.unwrap();
        let err = client
            .request_with_options(
                "slow_op",
                None,
                McpRequestOptions::new()
                    .with_timeout(Duration::from_millis(200))
                    .with_max_total_timeout(Duration::from_millis(45))
                    .with_progress(Arc::new(|_| {})),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("max total duration"));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let reasons = cancel_reasons.lock().unwrap().clone();
        assert!(
            reasons.iter().any(|r| r.contains("max total timeout")),
            "expected max total timeout cancel reason, got: {reasons:?}"
        );
        client.close().await.unwrap();
        srv.abort();
    }

    #[tokio::test]
    async fn test_clean_eof_after_stray_transport_error_reports_connection_closed() {
        use tokio::sync::mpsc;

        struct ScriptedRecvTransport {
            tx: crate::transport::InMemoryTransport,
            rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Option<anyhow::Result<JsonRpcMessage>>>>,
        }

        #[async_trait]
        impl McpTransport for ScriptedRecvTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                self.tx.send(msg).await
            }

            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
                self.rx.lock().await.recv().await.flatten()
            }

            async fn close(&self) -> anyhow::Result<()> {
                self.tx.close().await
            }
        }

        let (client_out, server_in) = crate::transport::InMemoryTransport::pair();
        let (recv_tx, recv_rx) = mpsc::unbounded_channel();
        let transport = Arc::new(ScriptedRecvTransport {
            tx: client_out,
            rx: tokio::sync::Mutex::new(recv_rx),
        });

        let srv = tokio::spawn(async move {
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_in.recv().await {
                let resp = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test-server", "version": "1.0" }
                    }),
                );
                let _ = recv_tx.send(Some(Ok(JsonRpcMessage::Response(resp))));
            }
            if let Some(Ok(_)) = server_in.recv().await {}
            // 1. Mid-stream stray transport error (non-fatal).
            let _ = recv_tx.send(Some(Err(anyhow::anyhow!("stray mid-stream glitch"))));
            // 2. Subsequent valid message arrives -> must reset last_transport_err.
            let _ = recv_tx.send(Some(Ok(JsonRpcMessage::Notification(
                JsonRpcNotification::new("notifications/tools/list_changed", None),
            ))));
            // 3. Call arrives -> close cleanly with EOF instead of replying.
            if let Some(Ok(_call_req)) = server_in.recv().await {
                let _ = recv_tx.send(None);
            }
        });

        let client = McpClient::connect(transport).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let err = client
            .call_tool("after_recovery", serde_json::json!({}), None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("MCP connection closed"),
            "clean EOF after later valid message must not report stale error: {msg}"
        );
        assert!(
            !msg.contains("stray mid-stream glitch"),
            "stale transport error must be cleared by subsequent Ok message: {msg}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn b7_stalled_writer() {
        struct StalledTransport {
            inner: crate::transport::InMemoryTransport,
            release: tokio_util::sync::CancellationToken,
        }
        #[async_trait::async_trait]
        impl McpTransport for StalledTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                if matches!(msg, JsonRpcMessage::Response(_)) {
                    self.release.cancelled().await;
                }
                self.inner.send(msg).await
            }
            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> { self.inner.recv().await }
            async fn close(&self) -> anyhow::Result<()> { self.inner.close().await }
        }
        let (inner, server) = crate::transport::InMemoryTransport::pair();
        let server = Arc::new(server);
        let release = tokio_util::sync::CancellationToken::new();
        let transport = Arc::new(StalledTransport { inner, release: release.clone() });
        let server_init = server.clone();
        let init = tokio::spawn(async move {
            let Some(Ok(JsonRpcMessage::Request(req))) = server_init.recv().await else { panic!("initialize") };
            server_init.send(JsonRpcMessage::Response(JsonRpcResponse::success(req.id, serde_json::json!({
                "protocolVersion":"2025-06-18", "capabilities":{}, "serverInfo":{"name":"test", "version":"1"}
            })))).await.unwrap();
            let _ = server_init.recv().await;
        });
        let client = McpClient::connect(transport).await.unwrap();
        init.await.unwrap();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        client.set_request_handler("custom/test", Arc::new(move |params, _| {
            let started = started_tx.clone();
            Box::pin(async move {
                let fail = params == Some(serde_json::json!({"fail":true}));
                let _ = started.send(fail);
                if fail { anyhow::bail!("fixture error"); }
                Ok(serde_json::json!({}))
            })
        }));
        let (error_tx, mut error_rx) = tokio::sync::mpsc::unbounded_channel();
        client.on_error(Arc::new(move |err| { let _ = error_tx.send(err); }));
        for id in 0..257 {
            server.send(JsonRpcMessage::Request(JsonRpcRequest::new(serde_json::json!(id), "ping", None))).await.unwrap();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(1), async {
            for id in 257..=258 {
                server.send(JsonRpcMessage::Request(JsonRpcRequest::new(serde_json::json!(id), "custom/test", Some(serde_json::json!({"fail": id == 258}))))).await.unwrap();
                assert_eq!(started_rx.recv().await, Some(id == 258));
                while !client.incoming_cancellation_tokens().is_empty() { tokio::task::yield_now().await; }
            }
            error_rx.recv().await.unwrap()
        }).await;
        release.cancel();
        client.close().await.unwrap();
        assert!(outcome.is_ok(), "handler must release permit before writer unblocks");
        assert!(outcome.unwrap().contains("MCP writer channel capacity"));
    }

    #[tokio::test]
    async fn enqueue_response_full_channel_does_not_block_reader_and_caps_fallback() {
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<JsonRpcMessage>(1);
        let fallback_permits = Arc::new(tokio::sync::Semaphore::new(1));
        let err_listeners: Arc<std::sync::Mutex<Vec<ErrorListener>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_errors = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_errors.clone();
        err_listeners
            .lock()
            .unwrap()
            .push(Arc::new(move |msg: String| {
                seen_clone.lock().unwrap().push(msg);
            }));
        let closed = Arc::new(AtomicBool::new(false));

        // 1. Fill channel so try_send hits TrySendError::Full.
        writer_tx
            .try_send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "fill", None,
            )))
            .unwrap();

        // 2. Enqueue first fallback response: must return immediately without blocking and deliver once drained.
        enqueue_response_with_timeout(
            &writer_tx,
            JsonRpcResponse::success(serde_json::json!(1), serde_json::json!({ "ok": 1 })),
            &fallback_permits,
            &err_listeners,
            &closed,
            Duration::from_millis(200),
        );
        // Drain filler + confirm fallback response arrives.
        let _filler = writer_rx.recv().await.unwrap();
        let delivered = tokio::time::timeout(Duration::from_millis(300), writer_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match delivered {
            JsonRpcMessage::Response(r) => assert_eq!(r.id, serde_json::json!(1)),
            other => panic!("expected Response, got {other:?}"),
        }
        assert!(seen_errors.lock().unwrap().is_empty());

        // 3. Fill channel again and saturate the 1 fallback permit without draining:
        //    first fallback acquires the permit and times out; second immediate call hits permit cap.
        writer_tx
            .try_send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "fill2", None,
            )))
            .unwrap();
        enqueue_response_with_timeout(
            &writer_tx,
            JsonRpcResponse::success(serde_json::json!(2), serde_json::json!({ "ok": 2 })),
            &fallback_permits,
            &err_listeners,
            &closed,
            Duration::from_millis(25),
        );
        enqueue_response_with_timeout(
            &writer_tx,
            JsonRpcResponse::success(serde_json::json!(3), serde_json::json!({ "ok": 3 })),
            &fallback_permits,
            &err_listeners,
            &closed,
            Duration::from_millis(25),
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        let errs = seen_errors.lock().unwrap().clone();
        assert!(
            errs.len() >= 2,
            "expected saturation + timeout errors surfaced to listeners, got {errs:?}"
        );

        // 4. After closed=true, saturation must NOT emit spurious listener noise.
        closed.store(true, Ordering::SeqCst);
        let before = seen_errors.lock().unwrap().len();
        enqueue_response_with_timeout(
            &writer_tx,
            JsonRpcResponse::success(serde_json::json!(4), serde_json::json!({ "ok": 4 })),
            &fallback_permits,
            &err_listeners,
            &closed,
            Duration::from_millis(25),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(seen_errors.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn cleanup_timeout_notifications() {
        use std::sync::atomic::AtomicUsize;

        struct RecordingTransport {
            cancels: Arc<std::sync::Mutex<Vec<String>>>,
            delay_send: bool,
            closed: AtomicBool,
            sent_count: AtomicUsize,
        }
        #[async_trait]
        impl McpTransport for RecordingTransport {
            async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
                if self.delay_send {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                self.sent_count.fetch_add(1, Ordering::SeqCst);
                if let JsonRpcMessage::Notification(n) = msg {
                    if n.method == "notifications/cancelled" {
                        let reason = n
                            .params
                            .as_ref()
                            .and_then(|p| p.get("reason"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        self.cancels.lock().unwrap().push(reason);
                    }
                }
                Ok(())
            }
            async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
                std::future::pending().await
            }
            async fn close(&self) -> anyhow::Result<()> {
                self.closed.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let make_client = |delay_send: bool| {
            let cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
            let tr = Arc::new(RecordingTransport {
                cancels: cancels.clone(),
                delay_send,
                closed: AtomicBool::new(false),
                sent_count: AtomicUsize::new(0),
            });
            let client = McpClient {
                transport: tr,
                pending_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
                progress_senders: Arc::new(std::sync::Mutex::new(HashMap::new())),
                incoming_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
                incoming_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
                request_handlers: Arc::new(std::sync::Mutex::new(HashMap::new())),
                notification_listeners: Arc::new(std::sync::Mutex::new(HashMap::new())),
                error_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
                close_listeners: Arc::new(std::sync::Mutex::new(Vec::new())),
                is_closed: Arc::new(AtomicBool::new(false)),
                server_protocol_version: Arc::new(RwLock::new(None)),
                server_info: Arc::new(RwLock::new(None)),
                server_capabilities: Arc::new(RwLock::new(None)),
                roots: Arc::new(Vec::new()),
                reader_task: Mutex::new(None),
                writer_task: Mutex::new(None),
            };
            (client, cancels)
        };

        // 1. Blocked during send -> 0 cancels, exact idle message.
        let (c1, k1) = make_client(true);
        let e1 = c1
            .request_with_options(
                "tools/list",
                None,
                McpRequestOptions::new().with_timeout(Duration::from_millis(40)),
            )
            .await
            .unwrap_err();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(e1.to_string(), "MCP request timed out after 40ms");
        assert!(k1.lock().unwrap().is_empty());
        assert!(lock_std(&c1.pending_requests).is_empty());
        assert!(lock_std(&c1.progress_senders).is_empty());

        // 2. initialize sent -> 0 cancels.
        let (c2, k2) = make_client(false);
        let e2 = c2
            .request_with_options(
                "initialize",
                Some(serde_json::json!({})),
                McpRequestOptions::new().with_timeout(Duration::from_millis(40)),
            )
            .await
            .unwrap_err();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(e2.to_string(), "MCP request timed out after 40ms");
        assert!(k2.lock().unwrap().is_empty());
        assert!(lock_std(&c2.pending_requests).is_empty());

        // 3. Normal sent request -> 1 cancel with exact idle reason.
        let (c3, k3) = make_client(false);
        let e3 = c3
            .request_with_options(
                "tools/list",
                None,
                McpRequestOptions::new().with_timeout(Duration::from_millis(40)),
            )
            .await
            .unwrap_err();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(e3.to_string(), "MCP request timed out after 40ms");
        assert_eq!(k3.lock().unwrap().as_slice(), ["timeout after 40ms"]);
        assert!(lock_std(&c3.pending_requests).is_empty());
        assert!(lock_std(&c3.progress_senders).is_empty());

        // 4. Continuous progress hitting max total timeout -> 1 cancel with exact total reason.
        let (c4, k4) = make_client(false);
        let progress_map = c4.progress_senders.clone();
        let feeder = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(15)).await;
                let tx = lock_std(&progress_map).values().next().cloned();
                if let Some(tx) = tx {
                    let _ = tx.try_send(McpProgressNotification {
                        progress_token: serde_json::json!("tok"),
                        progress: 1.0,
                        total: None,
                        message: None,
                    });
                }
            }
        });
        let e4 = c4
            .request_with_options(
                "tools/call",
                Some(serde_json::json!({ "name": "slow" })),
                McpRequestOptions::new()
                    .with_timeout(Duration::from_millis(80))
                    .with_max_total_timeout(Duration::from_millis(110))
                    .with_progress(Arc::new(|_| {})),
            )
            .await
            .unwrap_err();
        feeder.abort();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            e4.to_string(),
            "MCP request timed out after max total duration of 110ms"
        );
        assert_eq!(
            k4.lock().unwrap().as_slice(),
            ["max total timeout after 110ms"]
        );
        assert!(lock_std(&c4.pending_requests).is_empty());
        assert!(lock_std(&c4.progress_senders).is_empty());
    }
}
