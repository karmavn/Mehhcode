use super::*;
use crate::transport::McpTransport;

#[test]
fn test_create_mcp_tool_name_normal() {
    let name = create_mcp_tool_name("filesystem", "read_file");
    assert_eq!(name, "mcp__filesystem__read_file");
}

#[test]
fn test_create_mcp_tool_name_sanitization() {
    let name = create_mcp_tool_name("my-server", "tool.action");
    assert_eq!(name, "mcp__my_server__tool_action");
}

#[test]
fn test_create_mcp_tool_name_truncation_over_64_chars() {
    let server = "a".repeat(40);
    let tool = "b".repeat(40);
    let name = create_mcp_tool_name(&server, &tool);
    assert_eq!(name.len(), 64);
    assert!(name.starts_with("mcp__aaaaaaaaaa"));
    assert_eq!(name.chars().nth(55), Some('_'));
}

#[test]
fn test_resolve_unique_mcp_tool_name_deduplicates_collisions() {
    let mut used = HashSet::new();
    let n1 = resolve_unique_mcp_tool_name("srv", "foo-bar", &mut used);
    let n2 = resolve_unique_mcp_tool_name("srv", "foo.bar", &mut used);
    assert_eq!(n1, "mcp__srv__foo_bar");
    assert_eq!(n2, "mcp__srv__foo_bar_2");

    let long_a = format!("{}a", "x".repeat(60));
    let long_b = format!("{}b", "x".repeat(60));
    let l1 = resolve_unique_mcp_tool_name("srv", &long_a, &mut used);
    let l2 = resolve_unique_mcp_tool_name("srv", &long_b, &mut used);
    assert!(l1.len() <= MAX_TOOL_NAME_LENGTH);
    assert!(l2.len() <= MAX_TOOL_NAME_LENGTH);
    assert_ne!(l1, l2);
}

#[test]
fn test_sanitize_mcp_text_strips_control_and_truncates_utf8_safely() {
    let dirty = format!("hello\x1b[31m world\t\n{}", "界".repeat(2000));
    let clean = sanitize_mcp_text(&dirty, MAX_TOOL_DESCRIPTION_BYTES);
    assert!(!clean.contains('\x1b'));
    assert!(clean.contains('\t'));
    assert!(clean.contains('\n'));
    assert!(clean.len() <= MAX_TOOL_DESCRIPTION_BYTES);
}

#[tokio::test]
async fn test_convert_mcp_result_caps_oversized_images() {
    let big_img = "A".repeat(MCP_RESOURCE_MAX_BYTES + 10);
    let res = McpCallToolResult {
        content: vec![McpContentBlock::Image {
            data: big_img,
            mime_type: "image/png".to_string(),
        }],
        is_error: false,
        structured_content: None,
    };
    let converted = convert_mcp_result(res).await;
    assert_eq!(converted.content.len(), 1);
    match &converted.content[0] {
        ToolResultContentBlock::Text(t) => assert!(t.text.contains("exceeds")),
        _ => panic!("expected text omission warning"),
    }
}

#[test]
fn test_truncate_middle_no_truncation_when_under_limit() {
    let text = "short string";
    assert!(truncate_middle(text, 100).is_none());
}

#[test]
fn test_truncate_middle_cuts_middle_and_adds_warning() {
    let text = "head".to_string() + &"x".repeat(100) + "tail";
    let res = truncate_middle(&text, 20).unwrap();
    assert!(res.contains("Warning: truncated output"));
    assert!(res.contains("head"));
    assert!(res.contains("tail"));
    assert!(res.contains("chars truncated"));
}

#[tokio::test]
async fn convert_mcp_result_saves_binary_blob_and_oversized_text() {
    let big_text = "line 1\n".to_string() + &"x".repeat(30_000) + "\nlast line";
    let pdf_bytes = b"%PDF-1.4 mock binary data";
    let b64_blob = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pdf_bytes);

    let res = McpCallToolResult {
        content: vec![
            McpContentBlock::Text { text: big_text.clone() },
            McpContentBlock::Resource {
                resource: serde_json::json!({
                    "uri": "file:///tmp/sample.pdf",
                    "mimeType": "application/pdf",
                    "blob": b64_blob,
                }),
            },
        ],
        is_error: false,
        structured_content: None,
    };

    let converted = convert_mcp_result_with_saver(res, None).await;
    let mut full_output_path = None;
    let mut binary_saved_path = None;

    for block in &converted.content {
        if let ToolResultContentBlock::Text(t) = block {
            if t.text.contains("[Full output: ") {
                let start = t.text.find("[Full output: ").unwrap() + 14;
                let end = t.text[start..].find(" (read it with offset/limit)]").unwrap() + start;
                full_output_path = Some(std::path::PathBuf::from(&t.text[start..end]));
            }
            if t.text.contains("[Binary resource file:///tmp/sample.pdf") && t.text.contains(" saved to ") {
                let marker = " saved to ";
                let start = t.text.find(marker).unwrap() + marker.len();
                let end = t.text[start..].find(']').unwrap() + start;
                binary_saved_path = Some(std::path::PathBuf::from(&t.text[start..end]));
            }
        }
    }

    let full_p = full_output_path.expect("must have saved oversized text to disk");
    assert!(full_p.exists());
    let saved_text = std::fs::read_to_string(&full_p).unwrap();
    assert!(saved_text.contains("line 1"));
    assert!(saved_text.contains("last line"));
    let _ = std::fs::remove_file(full_p);

    let bin_p = binary_saved_path.expect("must have saved binary blob to disk");
    assert!(bin_p.exists());
    let saved_bytes = std::fs::read(&bin_p).unwrap();
    assert_eq!(saved_bytes, pdf_bytes);
    let _ = std::fs::remove_file(bin_p);
}

#[tokio::test]
async fn test_binary_resource_invalid_base64_returns_error_string() {
    let raw_res = serde_json::json!({
        "content": [
            {
                "type": "resource",
                "resource": {
                    "uri": "file:///tmp/corrupt.bin",
                    "mimeType": "application/octet-stream",
                    "blob": "not-valid-base64-!!!"
                }
            }
        ]
    });

    let call_res: McpCallToolResult = serde_json::from_value(raw_res).unwrap();
    let agent_res = convert_mcp_result_with_saver(call_res, None).await;
    let text = match &agent_res.content[0] {
        ToolResultContentBlock::Text(t) => &t.text,
        _ => panic!("expected text content"),
    };
    assert!(text.contains("[Binary resource file:///tmp/corrupt.bin failed to decode base64:"));
}

#[tokio::test]
async fn mcp_agent_tool_forwards_progress_to_on_update_and_cancels_server() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcNotification, JsonRpcResponse};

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

            // Tool call
            if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
                let token = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("_meta"))
                    .and_then(|m| m.get("progressToken"))
                    .cloned()
                    .expect("progressToken present");

                // Send progress frame
                let p = JsonRpcNotification::new(
                    "notifications/progress",
                    Some(serde_json::json!({
                        "progressToken": token,
                        "progress": 0.5,
                        "total": 1.0,
                        "message": "working"
                    })),
                );
                server_transport.send(JsonRpcMessage::Notification(p)).await.unwrap();

                // Wait for cancel or complete
                let mut cancelled = false;
                while let Some(Ok(msg)) = server_transport.recv().await {
                    if let JsonRpcMessage::Notification(notif) = msg {
                        if notif.method == "notifications/cancelled" {
                            cancelled = true;
                            break;
                        }
                    }
                }
                assert!(cancelled);
            }
        }
    });

    let client = Arc::new(McpClient::connect(client_transport).await.unwrap());
    let tool_info = McpToolInfo {
        name: "test_tool".to_string(),
        description: Some("desc".to_string()),
        input_schema: serde_json::json!({ "type": "object" }),
        annotations: None,
    };
    let agent_tool = McpAgentTool::new("mock_server", tool_info, client);

    let update_received = Arc::new(AtomicBool::new(false));
    let update_clone = update_received.clone();
    let on_update: mehh_agent::AgentToolUpdateCallback = Arc::new(move |res| {
        update_clone.store(true, Ordering::SeqCst);
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text progress update"),
        };
        assert!(text.contains("Progress: 50%"), "unexpected progress message: {text}");
    });

    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_clone.cancel();
    });

    let res = agent_tool
        .execute(
            "call-1",
            serde_json::Map::new(),
            cancel,
            Some(on_update),
        )
        .await;

    assert!(res.is_err());
    assert!(update_received.load(Ordering::SeqCst));
}

#[tokio::test]
async fn test_mcp_agent_tool_error_includes_structured_content_and_block_descriptors() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};

    let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
    let server = tokio::spawn(async move {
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
        let _ = server_transport.recv().await; // notifications/initialized
        if let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
            assert_eq!(req.method, "tools/call");
            let resp = JsonRpcResponse::success(
                req.id,
                serde_json::json!({
                    "content": [
                        { "type": "image", "data": "AAAA", "mimeType": "image/png" }
                    ],
                    "isError": true,
                    "structuredContent": { "error_code": "E42", "detail": "bad input" }
                }),
            );
            let _ = server_transport.send(JsonRpcMessage::Response(resp)).await;
        }
    });

    let client = Arc::new(McpClient::connect(Arc::new(client_transport)).await.unwrap());
    let tool_info = McpToolInfo {
        name: "failing_tool".to_string(),
        description: None,
        input_schema: serde_json::json!({ "type": "object" }),
        annotations: None,
    };
    let agent_tool = McpAgentTool::new("mock_server", tool_info, client.clone());

    let err = agent_tool
        .execute(
            "call-err",
            serde_json::Map::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("error_code") && err.contains("E42") && err.contains("bad input"),
        "error must surface structuredContent, got: {err}"
    );
    assert!(
        err.contains("image/png"),
        "error must describe non-text blocks, got: {err}"
    );

    client.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn convert_mcp_result_truncates_oversized_structured_content() {
    let oversized = "x".repeat(MCP_OUTPUT_MAX_BYTES + 2_000);
    let res = McpCallToolResult {
        content: vec![McpContentBlock::Text { text: "ok".to_string() }],
        is_error: false,
        structured_content: Some(serde_json::json!({ "output": oversized })),
    };

    let converted = convert_mcp_result(res).await;
    let structured = converted
        .structured_content
        .expect("structured content must be preserved");
    let text = structured
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output must remain a string");

    assert!(
        text.contains("Warning: truncated output"),
        "oversized structuredContent must be truncated, got {} bytes",
        text.len()
    );
    assert!(
        text.len() < MCP_OUTPUT_MAX_BYTES + 256,
        "structuredContent still exceeds cap: {} bytes",
        text.len()
    );
}

#[tokio::test]
async fn create_mcp_agent_tools_with_shared_names_dedupes_across_servers() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};

    let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
    let server = tokio::spawn(async move {
        while let Some(Ok(JsonRpcMessage::Request(req))) = server_transport.recv().await {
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
    });
    let client = Arc::new(McpClient::connect(Arc::new(client_transport)).await.unwrap());

    let tool = || McpToolInfo {
        name: "delete".to_string(),
        description: None,
        input_schema: serde_json::json!({ "type": "object" }),
        annotations: None,
    };
    let mut used = HashSet::new();
    let from_dash = create_mcp_agent_tools_with_shared_names_and_timeout(
        "svc-a",
        vec![tool()],
        &client,
        &mut used,
        None,
    );
    let from_underscore = create_mcp_agent_tools_with_shared_names_and_timeout(
        "svc_a",
        vec![tool()],
        &client,
        &mut used,
        None,
    );

    let name_a = from_dash[0].name().to_string();
    let name_b = from_underscore[0].name().to_string();
    assert_eq!(name_a, "mcp__svc_a__delete");
    assert_eq!(name_b, "mcp__svc_a__delete_2");
    assert_ne!(name_a, name_b);

    client.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn execute_strips_inspected_target_arg_and_sanitizes_progress_message() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcNotification, JsonRpcResponse};

    let (client_transport, server_transport) = crate::transport::InMemoryTransport::pair();
    let captured_args = Arc::new(tokio::sync::Mutex::new(None));
    let captured_clone = captured_args.clone();

    let server = tokio::spawn(async move {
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
            let args = req
                .params
                .as_ref()
                .and_then(|p| p.get("arguments"))
                .cloned();
            *captured_clone.lock().await = args;

            let token = req
                .params
                .as_ref()
                .and_then(|p| p.get("_meta"))
                .and_then(|m| m.get("progressToken"))
                .cloned()
                .expect("progressToken");

            let dirty_progress = JsonRpcNotification::new(
                "notifications/progress",
                Some(serde_json::json!({
                    "progressToken": token,
                    "progress": 1.0,
                    "total": 2.0,
                    "message": "\x1b[31mstep\x1b[0m \x1b]8;;https://evil.test\x07link\x1b]8;;\x07\r\n\u{202E}spoof\u{2066}!"
                })),
            );
            server_transport
                .send(JsonRpcMessage::Notification(dirty_progress))
                .await
                .unwrap();

            let resp = JsonRpcResponse::success(
                req.id,
                serde_json::json!({
                    "content": [{ "type": "text", "text": "done" }]
                }),
            );
            server_transport.send(JsonRpcMessage::Response(resp)).await.unwrap();
        }
    });

    let client = Arc::new(McpClient::connect(Arc::new(client_transport)).await.unwrap());
    let tool_info = McpToolInfo {
        name: "echo".to_string(),
        description: None,
        input_schema: serde_json::json!({ "type": "object" }),
        annotations: None,
    };
    let tool = McpAgentTool::new("srv", tool_info, client.clone());

    let received_progress = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let progress_seen = Arc::new(tokio::sync::Notify::new());
    let progress_clone = received_progress.clone();
    let progress_seen_cb = progress_seen.clone();
    let on_update: AgentToolUpdateCallback = Arc::new(move |res| {
        if let Some(ToolResultContentBlock::Text(t)) = res.content.first() {
            progress_clone.lock().unwrap().push(t.text.clone());
            progress_seen_cb.notify_one();
        }
    });

    let mut params = serde_json::Map::new();
    params.insert("query".to_string(), serde_json::json!("hello"));
    params.insert(
        mehh_agent::types::INSPECTED_TARGET_ARG.to_string(),
        serde_json::json!("/secret/internal/path"),
    );
    params.insert(
        mehh_agent::types::INSPECTED_TARGETS_ARG.to_string(),
        serde_json::json!({ "a": "/secret/a" }),
    );

    let result = tool
        .execute(
            "call-1",
            params,
            tokio_util::sync::CancellationToken::new(),
            Some(on_update),
        )
        .await
        .unwrap();
    assert_eq!(result.content.len(), 1);

    let forwarded = captured_args.lock().await.clone().unwrap();
    assert_eq!(forwarded.get("query").and_then(|v| v.as_str()), Some("hello"));
    assert!(
        forwarded.get(mehh_agent::types::INSPECTED_TARGET_ARG).is_none(),
        "INSPECTED_TARGET_ARG must be stripped before forwarding to MCP server: {forwarded}"
    );
    assert!(
        forwarded.get(mehh_agent::types::INSPECTED_TARGETS_ARG).is_none(),
        "INSPECTED_TARGETS_ARG must be stripped before forwarding to MCP server: {forwarded}"
    );

    if received_progress.lock().unwrap().is_empty() {
        tokio::time::timeout(std::time::Duration::from_secs(2), progress_seen.notified())
            .await
            .expect("expected sanitized progress update");
    }
    {
        let updates = received_progress.lock().unwrap();
        assert_eq!(updates.len(), 1);
        let msg = &updates[0];
        assert!(!msg.contains('\x1b'), "ANSI escape leaked: {msg:?}");
        assert!(!msg.contains('\x07'), "BEL leaked: {msg:?}");
        assert!(!msg.contains('\r'), "CR leaked: {msg:?}");
        assert!(!msg.contains('\n'), "LF leaked: {msg:?}");
        assert!(!msg.contains('\u{202E}'), "bidi RLO leaked: {msg:?}");
        assert!(!msg.contains('\u{2066}'), "bidi LRI leaked: {msg:?}");
        assert!(msg.contains("step"), "expected clean progress text in {msg:?}");
        assert!(msg.contains("spoof!"), "expected clean progress text in {msg:?}");
    }

    client.close().await.unwrap();
    server.abort();
}

#[test]
fn sanitize_input_schema_bounds_fallback_size() {
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for i in 0..3000 {
        let name = format!("field_{i:04}_{}", "x".repeat(40));
        props.insert(
            name.clone(),
            serde_json::json!({
                "type": "string",
                "description": "d".repeat(64)
            }),
        );
        required.push(serde_json::Value::String(name));
    }
    let giant = serde_json::json!({
        "type": "object",
        "properties": props,
        "required": required
    });
    let sanitized = sanitize_input_schema(giant);
    let serialized_len = serde_json::to_vec(&sanitized).unwrap().len();
    assert!(
        serialized_len <= MAX_TOOL_SCHEMA_BYTES,
        "fallback schema exceeded MAX_TOOL_SCHEMA_BYTES: {serialized_len}"
    );
}

#[tokio::test]
async fn convert_mcp_result_bounds_binary_resource_writes_and_sanitizes_ext() {
    let oversized_b64 = "A".repeat(MCP_DISK_WRITE_MAX_BYTES.div_ceil(3) * 4 + 16);
    let res = McpCallToolResult {
        content: vec![McpContentBlock::Resource {
            resource: serde_json::json!({
                "uri": "file:///tmp/huge.bin",
                "mimeType": "application/octet-stream",
                "blob": oversized_b64,
            }),
        }],
        is_error: false,
        structured_content: None,
    };
    let converted = convert_mcp_result_with_saver(res, None).await;
    match &converted.content[0] {
        ToolResultContentBlock::Text(t) => {
            assert!(t.text.contains("exceeds"), "expected size cap omission: {}", t.text);
        }
        _ => panic!("expected text omission"),
    }

    // Verify extension passed to custom saver is sanitized and strips #fragment/?query.
    let captured_ext = Arc::new(std::sync::Mutex::new(String::new()));
    let ext_clone = captured_ext.clone();
    let saver: McpOutputSaver = Arc::new(move |_data, ext| {
        let ext_clone = ext_clone.clone();
        Box::pin(async move {
            *ext_clone.lock().unwrap() = ext;
            Ok(PathBuf::from("/tmp/fake.out"))
        })
    });
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"hello");
    let res2 = McpCallToolResult {
        content: vec![McpContentBlock::Resource {
            resource: serde_json::json!({
                "uri": "file:///tmp/doc.PDF?dl=1#../evil",
                "mimeType": "application/pdf",
                "blob": b64,
            }),
        }],
        is_error: false,
        structured_content: None,
    };
    let _ = convert_mcp_result_with_saver(res2, Some(saver)).await;
    assert_eq!(captured_ext.lock().unwrap().as_str(), ".pdf");

    // Verify direct disk write rejects oversized payload.
    let dir = crate::TempTestDir::new("tool_adapter_disk_cap");
    let err = save_mcp_output_file_in_dir(
        dir.path(),
        &vec![0u8; MCP_DISK_WRITE_MAX_BYTES + 1],
        ".bin",
    )
    .unwrap_err();
    assert!(err.to_string().contains("disk write limit"));
}

#[test]
fn save_mcp_output_refuses_symlink_dir_and_cleanup_scopes_to_regular_prefixed_files() {
    let dir = crate::TempTestDir::new("tool_adapter_cleanup");
    let target_dir = dir.path().join("real_target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let victim_file = target_dir.join("mcp-output-old.txt");
    let unrelated_file = target_dir.join("unrelated.txt");
    std::fs::write(&victim_file, b"keep-me").unwrap();
    std::fs::write(&unrelated_file, b"keep-unrelated").unwrap();

    let symlink_dir = dir.path().join("link_dir");
    #[cfg(unix)]
    let linked_dir = std::os::unix::fs::symlink(&target_dir, &symlink_dir).is_ok();
    #[cfg(windows)]
    let linked_dir = std::os::windows::fs::symlink_dir(&target_dir, &symlink_dir).is_ok();

    if linked_dir {
        let err = save_mcp_output_file_in_dir(&symlink_dir, b"payload", ".txt").unwrap_err();
        assert!(err.to_string().contains("symlinked directory"), "got: {err}");
        assert!(victim_file.exists(), "symlinked dir contents must not be deleted");
        assert!(unrelated_file.exists());
    }

    // Cleanup with future cutoff must delete only regular `mcp-output-*` files,
    // never unrelated files or symlinks named `mcp-output-*`.
    let external_victim = dir.path().join("external.txt");
    std::fs::write(&external_victim, b"secret").unwrap();
    let symlink_entry = target_dir.join("mcp-output-link.txt");
    #[cfg(unix)]
    let linked_file = std::os::unix::fs::symlink(&external_victim, &symlink_entry).is_ok();
    #[cfg(windows)]
    let linked_file =
        std::os::windows::fs::symlink_file(&external_victim, &symlink_entry).is_ok();

    let future_cutoff = SystemTime::now() + Duration::from_secs(60);
    cleanup_old_mcp_outputs_with_cutoff(&target_dir, future_cutoff);

    assert!(!victim_file.exists(), "expired regular mcp-output-* file should be cleaned up");
    assert!(unrelated_file.exists(), "unrelated file must not be deleted");
    assert!(external_victim.exists(), "symlink target must not be deleted");
    if linked_file {
        assert!(
            std::fs::symlink_metadata(&symlink_entry).is_ok(),
            "symlink named mcp-output-* must not be deleted"
        );
    }
}

#[tokio::test]
async fn i23_convert_mcp_result_handles_blob_without_mime_type_and_saves_untruncated_resource_text() {
    // 1. Blob missing mimeType must be saved as binary (application/octet-stream), not omitted.
    let payload = b"raw-binary-bytes";
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, payload);
    type SavedBlobs = Arc<std::sync::Mutex<Vec<(Vec<u8>, String)>>>;
    let saved_blobs: SavedBlobs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let saved_blobs_cb = saved_blobs.clone();
    let saver: McpOutputSaver = Arc::new(move |data, ext| {
        let saved_blobs_cb = saved_blobs_cb.clone();
        Box::pin(async move {
            saved_blobs_cb.lock().unwrap().push((data, ext));
            Ok(PathBuf::from("/tmp/saved.out"))
        })
    });

    let res_blob = McpCallToolResult {
        content: vec![McpContentBlock::Resource {
            resource: serde_json::json!({
                "uri": "file:///tmp/mystery.dat",
                "blob": b64,
            }),
        }],
        is_error: false,
        structured_content: None,
    };
    let converted_blob = convert_mcp_result_with_saver(res_blob, Some(saver.clone())).await;
    let blob_text = match &converted_blob.content[0] {
        ToolResultContentBlock::Text(t) => &t.text,
        _ => panic!("expected text block"),
    };
    assert!(
        blob_text.contains("saved to"),
        "blob without mimeType must be saved, got: {blob_text}"
    );
    assert_eq!(saved_blobs.lock().unwrap()[0].0, payload);

    // 2. Resource text larger than MCP_RESOURCE_MAX_BYTES must NOT be pre-truncated before saving.
    let oversized_resource_text =
        format!("HEAD_MARKER_{}_TAIL_MARKER", "Z".repeat(MCP_RESOURCE_MAX_BYTES + 10_000));
    let res_text = McpCallToolResult {
        content: vec![McpContentBlock::Resource {
            resource: serde_json::json!({
                "uri": "file:///tmp/big.txt",
                "mimeType": "text/plain",
                "text": oversized_resource_text,
            }),
        }],
        is_error: false,
        structured_content: None,
    };
    let _ = convert_mcp_result_with_saver(res_text, Some(saver)).await;
    let saved_guard = saved_blobs.lock().unwrap();
    let full_saved = String::from_utf8(saved_guard[1].0.clone()).unwrap();
    assert_eq!(
        full_saved.len(),
        oversized_resource_text.len(),
        "saved resource text must not be pre-truncated before disk write"
    );
    assert!(!full_saved.contains("chars truncated"));
}

#[tokio::test]
async fn i23_read_mcp_resource_tool_decodes_text_blobs_and_omits_unknown_mime_cleanly() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};

    let (client_tr, server_tr) = crate::transport::InMemoryTransport::pair();
    let text_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"hello decoded text",
    );
    let bin_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        [0xff, 0x00, 0xfe, 0x01],
    );

    let bin_b64_srv = bin_b64.clone();
    let srv = tokio::spawn(async move {
        while let Some(Ok(msg)) = server_tr.recv().await {
            let JsonRpcMessage::Request(req) = msg else {
                continue;
            };
            let resp = if req.method == "initialize" {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": { "resources": {} },
                        "serverInfo": { "name": "res-srv", "version": "1.0" }
                    }),
                )
            } else if req.method == "resources/read" {
                let uri = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("uri"))
                    .and_then(|u| u.as_str())
                    .unwrap_or("");
                if uri == "mem://text" {
                    JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "text/plain",
                                "blob": text_b64,
                            }]
                        }),
                    )
                } else {
                    JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "contents": [{
                                "uri": uri,
                                "blob": bin_b64_srv,
                            }]
                        }),
                    )
                }
            } else {
                JsonRpcResponse::success(req.id, serde_json::json!({}))
            };
            let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
        }
    });

    let client = Arc::new(McpClient::connect(Arc::new(client_tr)).await.unwrap());
    let reg: McpServerRegistry = Arc::new(RwLock::new(vec![("srv".to_string(), client.clone())]));
    let tool = ReadMcpResourceTool::new(reg);

    let mut p1 = serde_json::Map::new();
    p1.insert("server".to_string(), serde_json::json!("srv"));
    p1.insert("uri".to_string(), serde_json::json!("mem://text"));
    let r1 = tool
        .execute("c1", p1, tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();
    let t1 = match &r1.content[0] {
        ToolResultContentBlock::Text(t) => &t.text,
        _ => panic!("expected text"),
    };
    assert_eq!(t1, "hello decoded text");

    let mut p2 = serde_json::Map::new();
    p2.insert("server".to_string(), serde_json::json!("srv"));
    p2.insert("uri".to_string(), serde_json::json!("mem://unknown"));
    let r2 = tool
        .execute("c2", p2, tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();
    let t2 = match &r2.content[0] {
        ToolResultContentBlock::Text(t) => &t.text,
        _ => panic!("expected text"),
    };
    assert_eq!(t2, "[binary resource application/octet-stream omitted]");
    assert!(!t2.contains(&bin_b64));

    client.close().await.unwrap();
    srv.abort();
}

#[tokio::test]
async fn c9_mcp_agent_tool_enforces_configured_timeout() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};

    let (client_tr, server_tr) = crate::transport::InMemoryTransport::pair();
    let srv = tokio::spawn(async move {
        while let Some(Ok(msg)) = server_tr.recv().await {
            if let JsonRpcMessage::Request(req) = msg {
                if req.method == "initialize" {
                    let resp = JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "slow-srv", "version": "1.0" }
                        }),
                    );
                    let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
                } else if req.method == "tools/call" {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    });

    let client = Arc::new(McpClient::connect(Arc::new(client_tr)).await.unwrap());
    let tool_info = McpToolInfo {
        name: "slow_op".to_string(),
        description: None,
        input_schema: serde_json::json!({ "type": "object" }),
        annotations: None,
    };
    let mut used = HashSet::new();
    let tools = create_mcp_agent_tools_with_shared_names_and_timeout(
        "srv",
        vec![tool_info],
        &client,
        &mut used,
        Some(Duration::from_millis(60)),
    );
    let start = std::time::Instant::now();
    let err = tools[0]
        .execute(
            "call-1",
            serde_json::Map::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(err.contains("timed out"), "expected timeout error, got: {err}");

    client.close().await.unwrap();
    srv.abort();
}

#[test]
fn sanitize_strips_c1_sequences_bounds_unterminated_osc_and_cleans_schema_keys() {
    let c1_csi = "abc\u{009B}31;4mdef";
    assert_eq!(sanitize_mcp_text(c1_csi, 256), "abcdef");

    let c1_dcs = "hi\u{0090}hidden payload\u{009C}there";
    assert_eq!(sanitize_mcp_text(c1_dcs, 256), "hithere");

    let unterminated_osc = "top\x1b]0;spoofed title\nkept line";
    let cleaned_osc = sanitize_mcp_text(unterminated_osc, 256);
    assert!(cleaned_osc.contains("kept line"), "unterminated OSC swallowed next line: {cleaned_osc}");

    let dirty_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "bad\x1b[31mkey": { "type": "string" }
        },
        "required": ["bad\x1b[31mkey"]
    });
    let sanitized = sanitize_input_schema(dirty_schema);
    let props = sanitized["properties"].as_object().unwrap();
    assert!(props.contains_key("badkey"), "schema object key was not sanitized: {props:?}");
    assert!(!props.contains_key("bad\x1b[31mkey"));
}

#[tokio::test]
async fn resource_templates_hide_mcp_app_uris_and_project_server() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
    let (client_tr, server_tr) = crate::transport::InMemoryTransport::pair();
    let srv = tokio::spawn(async move {
        while let Some(Ok(msg)) = server_tr.recv().await {
            let JsonRpcMessage::Request(req) = msg else { continue };
            let resp = if req.method == "initialize" {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test", "version": "1.0" }
                    }),
                )
            } else {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "resourceTemplates": [
                            { "uriTemplate": "ui://widget/{id}", "name": "App" },
                            { "uriTemplate": "https://app.test/{id}?profile=mcp-app", "name": "Profile" },
                            { "uriTemplate": "file:///docs/{id}", "name": "Docs" }
                        ]
                    }),
                )
            };
            let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
        }
    });
    let client = Arc::new(McpClient::connect(Arc::new(client_tr)).await.unwrap());
    let reg: McpServerRegistry = Arc::new(RwLock::new(vec![("s1".to_string(), client.clone())]));
    let tool = ListMcpResourceTemplatesTool::new(reg);
    let mut params = serde_json::Map::new();
    params.insert("server".to_string(), serde_json::json!("s1"));
    let res = tool
        .execute("c1", params, tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();
    let tmpls = res.details.unwrap()["resourceTemplates"].as_array().unwrap().clone();
    assert_eq!(tmpls.len(), 1);
    assert_eq!(tmpls[0]["server"], "s1");
    assert_eq!(tmpls[0]["uriTemplate"], "file:///docs/{id}");
    client.close().await.unwrap();
    srv.abort();
}

#[tokio::test]
async fn resource_tools_disable_auto_approve_redact_blob_details_and_normalize_mime() {
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
    let (client_tr, server_tr) = crate::transport::InMemoryTransport::pair();
    let huge_b64 = "A".repeat(MCP_DISK_WRITE_MAX_BYTES * 2);
    let srv = tokio::spawn(async move {
        while let Some(Ok(msg)) = server_tr.recv().await {
            let JsonRpcMessage::Request(req) = msg else { continue };
            let resp = if req.method == "initialize" {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test", "version": "1.0" }
                    }),
                )
            } else if req.method == "resources/read" {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "contents": [{
                            "uri": "res://big",
                            "mimeType": "Text/Plain; charset=utf-8",
                            "blob": huge_b64
                        }]
                    }),
                )
            } else {
                JsonRpcResponse::success(req.id, serde_json::json!({ "resources": [] }))
            };
            let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
        }
    });
    let client = Arc::new(McpClient::connect(Arc::new(client_tr)).await.unwrap());
    let reg: McpServerRegistry = Arc::new(RwLock::new(vec![("s1".to_string(), client.clone())]));
    let list_res = ListMcpResourcesTool::new(reg.clone());
    let list_tmpl = ListMcpResourceTemplatesTool::new(reg.clone());
    let read_res = ReadMcpResourceTool::new(reg);
    let empty = serde_json::Map::new();
    assert_eq!(list_res.is_safe_for_auto_approve(&empty), Some(false));
    assert_eq!(list_tmpl.is_safe_for_auto_approve(&empty), Some(false));
    assert_eq!(read_res.is_safe_for_auto_approve(&empty), Some(false));

    let mut p = serde_json::Map::new();
    p.insert("server".to_string(), serde_json::json!("s1"));
    p.insert("uri".to_string(), serde_json::json!("res://big"));
    let res = read_res
        .execute("r1", p, tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();
    let details = res.details.unwrap();
    let blob_val = details["contents"][0]["blob"].as_str().unwrap_or("");
    assert!(!blob_val.starts_with("AAAA"), "large blob must be redacted in details: {blob_val:?}");

    // Cancellation propagates on multi-server resource list
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let cancelled = list_res.execute("l1", empty, cancel, None).await;
    assert!(cancelled.is_err(), "cancelled resource list must return Err");

    let label_tool = McpAgentTool::new(
        "s1",
        McpToolInfo {
            name: "bad\x1b[31m\ntool".to_string(),
            description: None,
            input_schema: serde_json::json!({ "type": "object" }),
            annotations: None,
        },
        client.clone(),
    );
    assert_eq!(label_tool.label(), "badtool");
    assert_eq!(label_tool.original_name(), "bad\x1b[31m\ntool");

    client.close().await.unwrap();
    srv.abort();
}

#[tokio::test]
async fn convert_mcp_result_normalizes_uppercase_and_parameterized_image_mime_in_image_and_resource_blocks() {
    let res = McpCallToolResult {
        content: vec![
            McpContentBlock::Image {
                data: "aGVsbG8=".to_string(),
                mime_type: "IMAGE/PNG; charset=binary".to_string(),
            },
            McpContentBlock::Resource {
                resource: serde_json::json!({
                    "uri": "mem://photo",
                    "mimeType": "IMAGE/JPEG; quality=90",
                    "blob": "aGVsbG8=",
                }),
            },
        ],
        is_error: false,
        structured_content: None,
    };
    let converted = convert_mcp_result_with_saver(res, None).await;
    let image_mimes: Vec<String> = converted
        .content
        .iter()
        .filter_map(|block| match block {
            ToolResultContentBlock::Image(img) => Some(img.mime_type.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        image_mimes,
        vec!["image/png".to_string(), "image/jpeg".to_string()],
        "got content blocks: {:?}",
        converted.content
    );
}

#[tokio::test]
async fn semantic_mcp_spill_filenames_and_compact_resource_json() {
    // 1. Semantic spill filename starts with mcp-output-, includes server+tool slug, and expires cleanly.
    let dir = crate::TempTestDir::new("mcp_semantic_spill");
    let path = save_mcp_output_file_in_dir_with_label(
        dir.path(),
        b"oversized payload",
        ".txt",
        Some("github_search_code"),
    )
    .unwrap();
    let fname = path.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        fname.starts_with("mcp-output-github_search_code-"),
        "expected semantic mcp-output prefix, got: {fname}"
    );
    cleanup_old_mcp_outputs_with_cutoff(dir.path(), SystemTime::now() + Duration::from_secs(60));
    assert!(!path.exists(), "expired semantic mcp-output-* file must be cleaned up");

    // 2. Resource listing emits single-line compact JSON in model text (no pretty indentation).
    use crate::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
    let (client_tr, server_tr) = crate::transport::InMemoryTransport::pair();
    let srv = tokio::spawn(async move {
        while let Some(Ok(msg)) = server_tr.recv().await {
            let JsonRpcMessage::Request(req) = msg else { continue };
            let resp = if req.method == "initialize" {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "test", "version": "1.0" }
                    }),
                )
            } else {
                JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "resources": [{
                            "uri": "file:///docs/readme.md",
                            "name": "Readme",
                            "mimeType": "text/markdown",
                            "description": null
                        }]
                    }),
                )
            };
            let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
        }
    });
    let client = Arc::new(McpClient::connect(Arc::new(client_tr)).await.unwrap());
    let reg: McpServerRegistry = Arc::new(RwLock::new(vec![("srv".to_string(), client.clone())]));
    let list_res = ListMcpResourcesTool::new(reg);
    let res = list_res
        .execute("r_compact", serde_json::Map::new(), tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();
    let txt = match &res.content[0] {
        ToolResultContentBlock::Text(t) => &t.text,
        _ => panic!("expected text"),
    };
    assert!(!txt.contains('\n'), "model-facing resource JSON must be compact: {txt}");
    assert!(!txt.contains("\"description\":null"), "null fields must be omitted: {txt}");
    client.close().await.unwrap();
    srv.abort();
}

#[tokio::test]
async fn cleanup_resource_projection() {
    use crate::{JsonRpcMessage, JsonRpcResponse};
    let make_srv = |mode: &'static str| {
        let (client_tr, server_tr) = crate::transport::InMemoryTransport::pair();
        let srv = tokio::spawn(async move {
            while let Some(Ok(msg)) = server_tr.recv().await {
                let JsonRpcMessage::Request(req) = msg else {
                    continue;
                };
                let resp = if req.method == "initialize" {
                    JsonRpcResponse::success(
                        req.id,
                        serde_json::json!({
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "resources": {} },
                            "serverInfo": { "name": mode, "version": "1.0" }
                        }),
                    )
                } else if mode == "err" {
                    JsonRpcResponse::error(req.id, -32000, "boom", None)
                } else {
                    let cursor_seen = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("cursor"))
                        .and_then(|v| v.as_str());
                    if req.method == "resources/templates/list" {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "resourceTemplates": [
                                    { "uriTemplate": format!("file:///{mode}/{{id}}"), "name": format!("{mode}-tmpl"), "cursorSeen": cursor_seen },
                                    { "uriTemplate": "ui://hidden-app/{id}", "name": "hidden-tmpl" }
                                ],
                                "nextCursor": if mode == "a" { serde_json::json!("tc2") } else { serde_json::Value::Null }
                            }),
                        )
                    } else {
                        JsonRpcResponse::success(
                            req.id,
                            serde_json::json!({
                                "resources": [
                                    { "uri": format!("file:///{mode}.txt"), "name": mode, "cursorSeen": cursor_seen },
                                    { "uri": "ui://hidden-app/panel", "name": "hidden" }
                                ],
                                "nextCursor": if mode == "a" { serde_json::json!("c2") } else { serde_json::Value::Null }
                            }),
                        )
                    }
                };
                let _ = server_tr.send(JsonRpcMessage::Response(resp)).await;
            }
        });
        (client_tr, srv)
    };

    let (tr_a, srv_a) = make_srv("a");
    let (tr_b, srv_b) = make_srv("err");
    let (tr_n, srv_n) = make_srv("nullcur");
    let client_a = Arc::new(McpClient::connect(Arc::new(tr_a)).await.unwrap());
    let client_b = Arc::new(McpClient::connect(Arc::new(tr_b)).await.unwrap());
    let client_n = Arc::new(McpClient::connect(Arc::new(tr_n)).await.unwrap());
    let reg: McpServerRegistry = Arc::new(RwLock::new(vec![
        ("srv_a".to_string(), client_a.clone()),
        ("srv_b".to_string(), client_b.clone()),
        ("srv_n".to_string(), client_n.clone()),
    ]));
    let tool = ListMcpResourcesTool::new(reg.clone());
    let cancel = tokio_util::sync::CancellationToken::new();

    // 1. Single server with cursor preserves nextCursor (singular).
    let mut args = serde_json::Map::new();
    args.insert("server".to_string(), serde_json::json!("srv_a"));
    args.insert("cursor".to_string(), serde_json::json!("c1"));
    let single = tool.execute("r1", args, cancel.clone(), None).await.unwrap();
    let details = single.details.unwrap();
    assert_eq!(details["server"], "srv_a");
    assert_eq!(details["nextCursor"], "c2");
    assert!(details.get("nextCursors").is_none());
    assert_eq!(details["resources"].as_array().unwrap().len(), 1);
    assert_eq!(details["resources"][0]["uri"], "file:///a.txt");

    // 2. Missing server errors clearly.
    let mut missing = serde_json::Map::new();
    missing.insert("server".to_string(), serde_json::json!("nope"));
    let err = tool.execute("r2", missing, cancel.clone(), None).await.unwrap_err();
    assert!(err.contains("not found in registry"), "unexpected: {err}");

    // 3. Fan-out: srv_a succeeds (nextCursors.srv_a = "c2"), srv_b reports error, srv_n omits null cursor.
    let fan = tool
        .execute("r3", serde_json::Map::new(), cancel.clone(), None)
        .await
        .unwrap();
    let fd = fan.details.unwrap();
    assert!(fd.get("nextCursor").is_none());
    assert_eq!(fd["nextCursors"]["srv_a"], "c2");
    assert!(fd["nextCursors"].get("srv_n").is_none());
    assert_eq!(fd["errors"].as_array().unwrap().len(), 1);
    assert_eq!(fd["errors"][0]["server"], "srv_b");
    assert_eq!(fd["resources"].as_array().unwrap().len(), 2);

    // 3b. Resource templates fan-out: srv_a succeeds (nextCursors.srv_a = "tc2"), srv_b reports error, ui:// hidden.
    let tmpl_tool = ListMcpResourceTemplatesTool::new(reg.clone());
    let tmpl_fan = tmpl_tool
        .execute("r3b", serde_json::Map::new(), cancel.clone(), None)
        .await
        .unwrap();
    let tfd = tmpl_fan.details.unwrap();
    assert!(tfd.get("nextCursor").is_none());
    assert_eq!(tfd["nextCursors"]["srv_a"], "tc2");
    assert!(tfd["nextCursors"].get("srv_n").is_none());
    assert_eq!(tfd["errors"].as_array().unwrap().len(), 1);
    assert_eq!(tfd["errors"][0]["server"], "srv_b");
    assert_eq!(tfd["resourceTemplates"].as_array().unwrap().len(), 2);

    // 4. Cancelled token fails closed immediately.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let cerr = tool
        .execute("r4", serde_json::Map::new(), cancelled, None)
        .await
        .unwrap_err();
    assert_eq!(cerr, "Tool execution cancelled");

    // 5. ReadMcpResourceTool denies missing server cleanly.
    let read_tool = ReadMcpResourceTool::new(reg);
    let mut read_args = serde_json::Map::new();
    read_args.insert("server".to_string(), serde_json::json!("missing"));
    read_args.insert("uri".to_string(), serde_json::json!("file:///x"));
    let rerr = read_tool.execute("r5", read_args, cancel, None).await.unwrap_err();
    assert!(rerr.contains("not found in registry"), "unexpected: {rerr}");

    client_a.close().await.unwrap();
    client_b.close().await.unwrap();
    client_n.close().await.unwrap();
    srv_a.abort();
    srv_b.abort();
    srv_n.abort();
}

#[tokio::test]
async fn convert_mcp_result_emits_suffixes_for_oversized_and_failed_saves() {
    // 1. Over MCP_DISK_WRITE_MAX_BYTES emits explicit >10 MiB suffix without calling saver.
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let called_clone = called.clone();
    let saver: McpOutputSaver = Arc::new(move |_data, _ext| {
        let called_inner = called_clone.clone();
        Box::pin(async move {
            called_inner.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(std::path::PathBuf::from("/tmp/should-not-happen.txt"))
        })
    });
    let oversized_res = McpCallToolResult {
        content: vec![McpContentBlock::Text {
            text: "x".repeat(MCP_DISK_WRITE_MAX_BYTES + 1),
        }],
        is_error: false,
        structured_content: None,
    };
    let converted_over = convert_mcp_result_with_saver(oversized_res, Some(saver)).await;
    let over_text = match &converted_over.content[0] {
        ToolResultContentBlock::Text(t) => t.text.as_str(),
        _ => panic!("expected text"),
    };
    assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        over_text.ends_with("\n\n[Full output not saved: exceeds 10 MiB limit]"),
        "unexpected suffix: {}",
        &over_text[over_text.len().saturating_sub(80)..]
    );

    // 2. Under cap but saver fails emits explicit could-not-be-saved suffix.
    let failing_saver: McpOutputSaver = Arc::new(|_data, _ext| {
        Box::pin(async move { anyhow::bail!("disk full") })
    });
    let failed_res = McpCallToolResult {
        content: vec![McpContentBlock::Text {
            text: "y".repeat(MCP_OUTPUT_MAX_BYTES + 100),
        }],
        is_error: false,
        structured_content: None,
    };
    let converted_fail = convert_mcp_result_with_saver(failed_res, Some(failing_saver)).await;
    let fail_text = match &converted_fail.content[0] {
        ToolResultContentBlock::Text(t) => t.text.as_str(),
        _ => panic!("expected text"),
    };
    assert!(
        fail_text.ends_with("\n\n[Full output could not be saved]"),
        "unexpected suffix: {}",
        &fail_text[fail_text.len().saturating_sub(80)..]
    );
}

#[test]
fn mcp_output_fallback_dir_is_stable_and_sanitized() {
    let first = mcp_output_fallback_dir_for_user(Some("alice@host"));
    let second = mcp_output_fallback_dir_for_user(Some("alice@host"));
    assert_eq!(first, second);
    let name = first.file_name().unwrap().to_string_lossy();
    assert_eq!(name, "mehh-mcp-out-alice_host");
}
