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

    let (handler_started_tx, handler_started_rx) = tokio::sync::oneshot::channel();
    let handler_started_tx = std::sync::Mutex::new(Some(handler_started_tx));

    let srv = tokio::spawn({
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

            let _ = tokio::time::timeout(Duration::from_secs(2), handler_started_rx).await;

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
    let cancelled_notify = Arc::new(tokio::sync::Notify::new());
    let notify_clone = cancelled_notify.clone();

    client.set_request_handler(
        "custom/long_op",
        Arc::new(move |_params, token| {
            if let Some(tx) = handler_started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let flag = flag_clone.clone();
            let notify = notify_clone.clone();
            Box::pin(async move {
                token.cancelled().await;
                flag.store(true, Ordering::SeqCst);
                notify.notify_one();
                Ok(serde_json::json!({ "status": "aborted" }))
            })
        }),
    );

    let notified = tokio::time::timeout(Duration::from_secs(2), cancelled_notify.notified()).await;
    assert!(notified.is_ok(), "cancellation handler must run");
    assert!(cancelled_flag.load(Ordering::SeqCst));
    let _ = srv.await;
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
    let notif_notify = Arc::new(tokio::sync::Notify::new());
    let notif_notify_cb = notif_notify.clone();
    client.on_notification(
        "notifications/custom_event",
        Arc::new(move |params| {
            if let Some(p) = params {
                if p.get("key") == Some(&serde_json::json!("value")) {
                    notif_clone.store(true, Ordering::SeqCst);
                    notif_notify_cb.notify_one();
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

    assert!(
        tokio::time::timeout(Duration::from_secs(2), notif_notify.notified())
            .await
            .is_ok(),
        "notification must be delivered"
    );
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
                        if r.contains("max total timeout") {
                            break;
                        }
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
    let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    let reasons = cancel_reasons.lock().unwrap().clone();
    assert!(
        reasons.iter().any(|r| r.contains("max total timeout")),
        "expected max total timeout cancel reason, got: {reasons:?}"
    );
    client.close().await.unwrap();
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

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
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
        let _ = ready_tx.send(());
        // 3. Call arrives -> close cleanly with EOF instead of replying.
        if let Some(Ok(_call_req)) = server_in.recv().await {
            let _ = recv_tx.send(None);
        }
    });

    let client = McpClient::connect(transport).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), ready_rx)
        .await
        .unwrap();
    tokio::task::yield_now().await;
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
    let (err_tx, mut err_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    err_listeners
        .lock()
        .unwrap()
        .push(Arc::new(move |msg: String| {
            seen_clone.lock().unwrap().push(msg.clone());
            let _ = err_tx.send(msg);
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
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(2), err_rx.recv())
                .await
                .unwrap()
                .is_some()
        );
    }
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
    tokio::task::yield_now().await;
    assert_eq!(seen_errors.lock().unwrap().len(), before);
}

#[tokio::test]
async fn cleanup_timeout_notifications() {
    use std::sync::atomic::AtomicUsize;

    struct RecordingTransport {
        cancels: Arc<std::sync::Mutex<Vec<String>>>,
        cancel_notify: Arc<tokio::sync::Notify>,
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
                    self.cancel_notify.notify_waiters();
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
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let tr = Arc::new(RecordingTransport {
            cancels: cancels.clone(),
            cancel_notify: cancel_notify.clone(),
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
        (client, cancels, cancel_notify)
    };

    // 1. Blocked during send -> 0 cancels, exact idle message.
    let (c1, k1, _) = make_client(true);
    let e1 = c1
        .request_with_options(
            "tools/list",
            None,
            McpRequestOptions::new().with_timeout(Duration::from_millis(40)),
        )
        .await
        .unwrap_err();
    tokio::task::yield_now().await;
    assert_eq!(e1.to_string(), "MCP request timed out after 40ms");
    assert!(k1.lock().unwrap().is_empty());
    assert!(lock_std(&c1.pending_requests).is_empty());
    assert!(lock_std(&c1.progress_senders).is_empty());

    // 2. initialize sent -> 0 cancels.
    let (c2, k2, _) = make_client(false);
    let e2 = c2
        .request_with_options(
            "initialize",
            Some(serde_json::json!({})),
            McpRequestOptions::new().with_timeout(Duration::from_millis(40)),
        )
        .await
        .unwrap_err();
    tokio::task::yield_now().await;
    assert_eq!(e2.to_string(), "MCP request timed out after 40ms");
    assert!(k2.lock().unwrap().is_empty());
    assert!(lock_std(&c2.pending_requests).is_empty());

    // 3. Normal sent request -> 1 cancel with exact idle reason.
    let (c3, k3, n3) = make_client(false);
    let e3 = c3
        .request_with_options(
            "tools/list",
            None,
            McpRequestOptions::new().with_timeout(Duration::from_millis(40)),
        )
        .await
        .unwrap_err();
    if k3.lock().unwrap().is_empty() {
        tokio::time::timeout(Duration::from_secs(2), n3.notified())
            .await
            .unwrap();
    }
    assert_eq!(e3.to_string(), "MCP request timed out after 40ms");
    assert_eq!(k3.lock().unwrap().as_slice(), ["timeout after 40ms"]);
    assert!(lock_std(&c3.pending_requests).is_empty());
    assert!(lock_std(&c3.progress_senders).is_empty());

    // 4. Continuous progress hitting max total timeout -> 1 cancel with exact total reason.
    let (c4, k4, n4) = make_client(false);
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
    if k4.lock().unwrap().is_empty() {
        tokio::time::timeout(Duration::from_secs(2), n4.notified())
            .await
            .unwrap();
    }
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

#[tokio::test]
async fn cleanup_client_teardown() {
    use std::sync::atomic::AtomicUsize;

    // 1. Real reader loop transport error followed by clean EOF notifies error + close listener
    //    exactly once, clears pending/progress, and delivers the final transport error.
    struct ErrThenEofTransport {
        req_sent: Arc<tokio::sync::Notify>,
        trigger_err: Arc<tokio::sync::Notify>,
        init_tx: tokio::sync::mpsc::UnboundedSender<JsonRpcMessage>,
        init_rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<JsonRpcMessage>>,
        step: AtomicUsize,
        closed: AtomicBool,
    }
    #[async_trait]
    impl McpTransport for ErrThenEofTransport {
        async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
            if let JsonRpcMessage::Request(req) = msg {
                if req.method == "initialize" {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": { "name": "err-eof", "version": "1" }
                        }),
                    );
                    let _ = self.init_tx.send(JsonRpcMessage::Response(resp));
                } else {
                    self.req_sent.notify_one();
                }
            }
            Ok(())
        }
        async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
            let mut rx = self.init_rx.lock().await;
            if let Ok(msg) = rx.try_recv() {
                return Some(Ok(msg));
            }
            drop(rx);
            match self.step.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    self.trigger_err.notified().await;
                    Some(Err(anyhow::anyhow!("boom-io")))
                }
                _ => None,
            }
        }
        async fn close(&self) -> anyhow::Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    let (init_tx, init_rx) = tokio::sync::mpsc::unbounded_channel();
    let req_sent = Arc::new(tokio::sync::Notify::new());
    let trigger_err = Arc::new(tokio::sync::Notify::new());
    let tr = Arc::new(ErrThenEofTransport {
        req_sent: req_sent.clone(),
        trigger_err: trigger_err.clone(),
        init_tx,
        init_rx: tokio::sync::Mutex::new(init_rx),
        step: AtomicUsize::new(0),
        closed: AtomicBool::new(false),
    });
    let client = Arc::new(
        McpClient::connect_with_roots_and_timeout(tr.clone(), Vec::new(), Duration::from_secs(2))
            .await
            .unwrap(),
    );
    let close_calls = Arc::new(AtomicUsize::new(0));
    let err_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cc = close_calls.clone();
    client.on_close(Arc::new(move || {
        cc.fetch_add(1, Ordering::SeqCst);
    }));
    let ec = err_calls.clone();
    client.on_error(Arc::new(move |msg| {
        ec.lock().unwrap().push(msg);
    }));

    let client_req = client.clone();
    let inflight = tokio::spawn(async move {
        let opts = McpRequestOptions {
            timeout: Some(Duration::from_secs(2)),
            on_progress: Some(Arc::new(|_| {})),
            ..Default::default()
        };
        client_req.request_with_options("tools/list", None, opts).await
    });
    req_sent.notified().await;
    trigger_err.notify_one();

    let inflight_err = inflight.await.unwrap().unwrap_err();
    assert!(
        inflight_err.to_string().contains("boom-io"),
        "unexpected inflight error: {inflight_err}"
    );
    for _ in 0..20 {
        if close_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        err_calls.lock().unwrap().as_slice(),
        &["MCP transport error: boom-io".to_string()]
    );
    assert_eq!(close_calls.load(Ordering::SeqCst), 1, "close listener must fire once");
    assert!(lock_std(&client.pending_requests).is_empty());
    assert!(lock_std(&client.progress_senders).is_empty());
    client.close().await.unwrap();
    client.close().await.unwrap();
    assert_eq!(close_calls.load(Ordering::SeqCst), 1, "subsequent close() must not re-fire");

    // 2. Real reader clean EOF via InMemoryTransport + double close idempotency.
    let (ctr, str_tr) = crate::transport::InMemoryTransport::pair();
    let srv = tokio::spawn(async move {
        if let Some(Ok(JsonRpcMessage::Request(req))) = str_tr.recv().await {
            let resp = JsonRpcResponse::success(
                req.id,
                serde_json::json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "serverInfo": { "name": "td", "version": "1" }
                }),
            );
            let _ = str_tr.send(JsonRpcMessage::Response(resp)).await;
        }
        let _ = str_tr.recv().await;
        drop(str_tr);
    });
    let connected = McpClient::connect(Arc::new(ctr)).await.unwrap();
    let eof_close_calls = Arc::new(AtomicUsize::new(0));
    let ecc = eof_close_calls.clone();
    connected.on_close(Arc::new(move || {
        ecc.fetch_add(1, Ordering::SeqCst);
    }));
    let _ = srv.await;
    for _ in 0..20 {
        if eof_close_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(eof_close_calls.load(Ordering::SeqCst), 1);
    connected.close().await.unwrap();
    assert_eq!(eof_close_calls.load(Ordering::SeqCst), 1);

    // 3. Drop outside any tokio runtime must not panic.
    let (drop_tr, _drop_srv) = crate::transport::InMemoryTransport::pair();
    let drop_client = McpClient::connect_with_roots_and_timeout(
        Arc::new(drop_tr),
        Vec::new(),
        Duration::from_millis(50),
    )
    .await
    .err();
    let _ = drop_client;
    let dummy_tr = Arc::new(SlowSendTransport {
        closed: Arc::new(AtomicBool::new(false)),
    });
    let orphan_client = McpClient {
        transport: dummy_tr,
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
    std::thread::spawn(move || {
        drop(orphan_client);
    })
    .join()
    .expect("Drop outside runtime must not panic");
}

#[tokio::test]
async fn reader_terminates_after_consecutive_parse_errors_and_resets_on_ok() {
    use std::sync::atomic::AtomicUsize;

    struct ErrorFloodTransport {
        errors_before_ok: usize,
        total_emitted: AtomicUsize,
        closed: AtomicBool,
    }
    #[async_trait]
    impl McpTransport for ErrorFloodTransport {
        async fn send(&self, _msg: JsonRpcMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
            let idx = self.total_emitted.fetch_add(1, Ordering::SeqCst);
            if self.errors_before_ok > 0 && idx == self.errors_before_ok {
                return Some(Ok(JsonRpcMessage::Notification(JsonRpcNotification::new(
                    "notifications/progress",
                    None,
                ))));
            }
            if idx % 2 == 0 {
                Some(Err(anyhow::anyhow!(
                    "MCP child stdout contained invalid UTF-8: invalid byte"
                )))
            } else {
                Some(Err(anyhow::anyhow!(
                    "Failed to parse JSON-RPC line from child stdout: expected value"
                )))
            }
        }
        async fn close(&self) -> anyhow::Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    // 1. Stream flooding invalid UTF-8 / non-JSON errors terminates after 32 consecutive errors.
    let tr = Arc::new(ErrorFloodTransport {
        errors_before_ok: 0,
        total_emitted: AtomicUsize::new(0),
        closed: AtomicBool::new(false),
    });
    let closed_flag = Arc::new(AtomicBool::new(false));
    let close_calls = Arc::new(AtomicUsize::new(0));
    let close_listeners = Arc::new(std::sync::Mutex::new(Vec::<CloseListener>::new()));
    let cc = close_calls.clone();
    lock_std(&close_listeners).push(Arc::new(move || {
        cc.fetch_add(1, Ordering::SeqCst);
    }));
    let err_listeners = Arc::new(std::sync::Mutex::new(Vec::<ErrorListener>::new()));
    let seen_errs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let se = seen_errs.clone();
    lock_std(&err_listeners).push(Arc::new(move |msg| {
        se.lock().unwrap().push(msg);
    }));
    let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(8);
    let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let (req_tx, req_rx) = oneshot::channel();
    lock_std(&pending).insert("1".to_string(), req_tx);

    let handle = reader::spawn_reader_loop(reader::ReaderContext {
        transport_reader: tr.clone(),
        writer_tx,
        pending_reader: pending.clone(),
        progress_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        incoming_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        incoming_tasks_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        handlers_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        notif_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        err_reader: err_listeners,
        close_reader: close_listeners,
        closed_reader: closed_flag.clone(),
        roots_reader: Arc::new(Vec::new()),
    });

    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("reader must terminate instead of looping forever")
        .unwrap();
    assert_eq!(tr.total_emitted.load(Ordering::SeqCst), 32);
    assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    assert!(closed_flag.load(Ordering::SeqCst));
    assert!(lock_std(&pending).is_empty());
    let req_err = req_rx.await.unwrap().unwrap_err();
    assert!(req_err.contains("32 consecutive errors"), "got: {req_err}");
    assert_eq!(seen_errs.lock().unwrap().len(), 32);

    // 2. A valid message resets the consecutive error counter (31 errors + Ok + 32 errors = 64 reads).
    let tr_reset = Arc::new(ErrorFloodTransport {
        errors_before_ok: 31,
        total_emitted: AtomicUsize::new(0),
        closed: AtomicBool::new(false),
    });
    let (writer_tx2, _writer_rx2) = tokio::sync::mpsc::channel(8);
    let handle2 = reader::spawn_reader_loop(reader::ReaderContext {
        transport_reader: tr_reset.clone(),
        writer_tx: writer_tx2,
        pending_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        progress_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        incoming_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        incoming_tasks_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        handlers_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        notif_reader: Arc::new(std::sync::Mutex::new(HashMap::new())),
        err_reader: Arc::new(std::sync::Mutex::new(Vec::new())),
        close_reader: Arc::new(std::sync::Mutex::new(Vec::new())),
        closed_reader: Arc::new(AtomicBool::new(false)),
        roots_reader: Arc::new(Vec::new()),
    });
    tokio::time::timeout(Duration::from_secs(2), handle2)
        .await
        .expect("reader with reset must terminate cleanly")
        .unwrap();
    assert_eq!(tr_reset.total_emitted.load(Ordering::SeqCst), 64);
}

#[tokio::test]
async fn dropping_request_during_send_emits_cancel_except_initialize() {
    struct HangAfterPollTransport {
        req_started: Arc<tokio::sync::Notify>,
        cancel_seen: Arc<tokio::sync::Notify>,
        cancels: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }
    #[async_trait]
    impl McpTransport for HangAfterPollTransport {
        async fn send(&self, msg: JsonRpcMessage) -> anyhow::Result<()> {
            match msg {
                JsonRpcMessage::Request(_) => {
                    self.req_started.notify_one();
                    std::future::pending().await
                }
                JsonRpcMessage::Notification(n) if n.method == "notifications/cancelled" => {
                    if let Some(p) = n.params {
                        self.cancels.lock().unwrap().push(p);
                    }
                    self.cancel_seen.notify_waiters();
                    Ok(())
                }
                _ => Ok(()),
            }
        }
        async fn recv(&self) -> Option<anyhow::Result<JsonRpcMessage>> {
            std::future::pending().await
        }
        async fn close(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let make_client = || {
        let req_started = Arc::new(tokio::sync::Notify::new());
        let cancel_seen = Arc::new(tokio::sync::Notify::new());
        let cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tr = Arc::new(HangAfterPollTransport {
            req_started: req_started.clone(),
            cancel_seen: cancel_seen.clone(),
            cancels: cancels.clone(),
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
        (client, req_started, cancel_seen, cancels)
    };

    // Non-initialize request dropped mid-send emits notifications/cancelled.
    let (client, req_started, cancel_seen, cancels) = make_client();
    {
        let fut = client.request_with_options("tools/call", None, McpRequestOptions::new());
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("send should hang"),
            _ = req_started.notified() => {}
        }
    }
    tokio::time::timeout(Duration::from_secs(1), cancel_seen.notified())
        .await
        .expect("drop during send_fut must emit notifications/cancelled");
    assert_eq!(cancels.lock().unwrap().len(), 1);
    assert!(lock_std(&client.pending_requests).is_empty());

    // initialize dropped mid-send must NOT emit notifications/cancelled.
    let (init_client, init_started, _init_cancel_seen, init_cancels) = make_client();
    {
        let fut = init_client.request_with_options("initialize", None, McpRequestOptions::new());
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("send should hang"),
            _ = init_started.notified() => {}
        }
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(init_cancels.lock().unwrap().is_empty());
}
