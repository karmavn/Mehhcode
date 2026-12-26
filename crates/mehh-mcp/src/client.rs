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

fn lock_std<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

mod reader;
#[cfg(test)]
use reader::enqueue_response_with_timeout;
mod request;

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

        let reader_handle = reader::spawn_reader_loop(reader::ReaderContext {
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
mod client_tests;
