use super::*;
use crate::stream::create_event_stream;

#[test]
fn glm_wire_uses_family_boundaries() {
    let mut model = test_model();
    for (id, expected) in [("zhipu/GLM-5", true), ("glm-4.5-air", true), ("glm-50", false), ("glm-4.50", false)] {
        model.id = id.into();
        assert_eq!(expects_reasoning_content(&model), expected, "{id}");
    }
}

fn test_model() -> Model {
    Model {
        id: "gpt-4o".to_string(),
        name: "GPT-4o".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        reasoning: false,
        input: vec!["text".to_string(), "image".to_string()],
        cost: ModelCost {
            input: 2.5,
            output: 10.0,
            cache_read: 1.25,
            cache_write: 0.0,
        },
        context_window: 128_000,
        max_tokens: 4096,
        headers: None,
        ..Default::default()
    }
}

#[test]
fn test_build_openai_request() {
    let model = test_model();
    let mut params = serde_json::Map::new();
    params.insert("type".to_string(), serde_json::json!("object"));

    let context = Context {
        system_prompt: Some("You are an expert assistant.".to_string()),
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("Calculate 42 * 2".to_string()),
                timestamp: 1000,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: "call_calc1".to_string(),
                    name: "calculator".to_string(),
                    arguments: {
                        let mut m = serde_json::Map::new();
                        m.insert("expr".to_string(), serde_json::json!("42 * 2"));
                        m
                    },
                    arguments_error: None,
                    thought_signature: None,
                })],
                api: "openai-completions".to_string(),
                provider: "openai".to_string(),
                model: "gpt-4o".to_string(),
                response_id: Some("chatcmpl-1".to_string()),
                usage: Usage {
                    input: 20,
                    output: 10,
                    cache_read: 0,
                    cache_write: 0,
                    total_tokens: 30,
                    cost: UsageCost {
                        input: 0.0,
                        output: 0.0,
                        cache_read: 0.0,
                        cache_write: 0.0,
                        total: 0.0,
                    },
                },
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 1001,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call_calc1".to_string(),
                tool_name: "calculator".to_string(),
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text: "84".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                timestamp: 1002,
                duration_ms: None,
                usage: None,
            }),
        ],
        tools: Some(vec![ToolDefinition {
            name: "calculator".to_string(),
            description: "Evaluates expressions".to_string(),
            parameters: serde_json::Value::Object(params),
            input_examples: Vec::new(),
        }]),
    };

    let options = StreamOptions {
        api_key: Some("sk-test".to_string()),
        temperature: Some(0.7),
        max_tokens: Some(2048),
        reasoning: Some(ThinkingLevel::High),
        session_id: None,
        headers: None,
        ..Default::default()
    };

    let req = build_openai_request(&model, &context, &options);

    assert_eq!(req["model"], "gpt-4o");
    assert_eq!(req["stream"], true);
    assert_eq!(req["stream_options"]["include_usage"], true);
    assert_eq!(req["temperature"], 0.7);
    assert_eq!(req["max_tokens"], 2048);
    assert!(req.get("max_completion_tokens").is_none());
    assert!(req.get("reasoning_effort").is_none());

    let tools = req["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["function"]["name"], "calculator");

    let msgs = req["messages"].as_array().expect("messages array");
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[0]["role"], "system");
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[2]["role"], "assistant");
    assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_calc1");
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[3]["tool_call_id"], "call_calc1");
    assert_eq!(msgs[3]["content"], "84");
}

#[test]
fn test_build_openai_request_o3_reasoning() {
    let mut model = test_model();
    model.id = "o3-mini".to_string();
    model.reasoning = true;
    let context = Context::default();
    let options = StreamOptions {
        temperature: Some(0.7),
        max_tokens: Some(4096),
        reasoning: Some(ThinkingLevel::High),
        ..Default::default()
    };
    let req = build_openai_request(&model, &context, &options);
    assert_eq!(req["model"], "o3-mini");
    assert!(req.get("temperature").is_none(), "reasoning model must omit temperature");
    assert_eq!(req["max_completion_tokens"], 4096);
    assert!(req.get("max_tokens").is_none());
    assert_eq!(req["reasoning_effort"], "high");
}

#[test]
fn test_process_openai_sse_events_text_and_tool_call() {
    let model = test_model();
    let (sender, _stream) = create_event_stream();

    let chunks = vec![
        serde_json::json!({
            "id": "chatcmpl-test01",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": "I will check the "
                },
                "finish_reason": null
            }]
        })
        .to_string(),
        serde_json::json!({
            "id": "chatcmpl-test01",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "weather for you."
                },
                "finish_reason": null
            }]
        })
        .to_string(),
        // Tool call streamed in chunks
        serde_json::json!({
            "id": "chatcmpl-test01",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_weather99",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": ""
                        }
                    }]
                },
                "finish_reason": null
            }]
        })
        .to_string(),
        serde_json::json!({
            "id": "chatcmpl-test01",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": "{\"city\":"
                        }
                    }]
                },
                "finish_reason": null
            }]
        })
        .to_string(),
        serde_json::json!({
            "id": "chatcmpl-test01",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": " \"Boston\"}"
                        }
                    }]
                },
                "finish_reason": null
            }]
        })
        .to_string(),
        serde_json::json!({
            "id": "chatcmpl-test01",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 55,
                "completion_tokens": 28,
                "total_tokens": 83,
                "prompt_tokens_details": {
                    "cached_tokens": 10
                }
            }
        })
        .to_string(),
        "[DONE]".to_string(),
    ];

    let sse_events: Vec<SseEvent> = chunks
        .into_iter()
        .map(|data| SseEvent {
            event: None,
            data,
        })
        .collect();

    let result = process_openai_sse_events(&model, &sse_events, &sender);

    assert_eq!(result.response_id.as_deref(), Some("chatcmpl-test01"));
    assert_eq!(result.stop_reason, StopReason::ToolUse);
    // prompt_tokens (55) includes 10 cached tokens; only 45 are billed as input.
    assert_eq!(result.usage.input, 45);
    assert_eq!(result.usage.output, 28);
    assert_eq!(result.usage.total_tokens, 83);
    assert_eq!(result.usage.cache_read, 10);
    assert_eq!(result.content.len(), 2);

    // Block 0: Text
    match &result.content[0] {
        AssistantContentBlock::Text(tc) => {
            assert_eq!(tc.text, "I will check the weather for you.");
        }
        _ => panic!("Expected Text block at index 0"),
    }

    // Block 1: Tool call
    match &result.content[1] {
        AssistantContentBlock::ToolCall(tc) => {
            assert_eq!(tc.id, "call_weather99");
            assert_eq!(tc.name, "get_weather");
            assert_eq!(tc.arguments["city"], "Boston");
        }
        _ => panic!("Expected ToolCall block at index 1"),
    }
}

#[test]
fn build_request_normalizes_pipe_ids_to_40_chars() {
    let model = Model {
        id: "gpt-4o".to_string(),
        name: "GPT-4o".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        base_url: "".to_string(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: 4096,
        headers: None,
        ..Default::default()
    };

    let pipe_id = "call_pAYbIr76hXIjncD9UE4eGfnS|t5nnb2qYMFWGSsr13fhCd1CaCu3t3qONEPuOudu4HSVEtA8YJSL6FAZUxvoOoD792VIJWl91g87EdqsCWp9krVsdBysQoDaf9lMCLb8BS4EYi4gQd5kBQBYLlgD71PYwvf+TbMD9J9/5OMD42oxSRj8H+vRf78/l2Xla33LWz4nOgsddBlbvabICRs8GHt5C9PK5keFtzyi3lsyVKNlfduK3iphsZqs4MLv4zyGJnvZo/+QzShyk5xnMSQX/f98+aEoNflEApCdEOXipipgeiNWnpFSHbcwmMkZoJhURNu+JEz3xCh1mrXeYoN5o+trLL3IXJacSsLYXDrYTipZZbJFRPAucgbnjYBC+/ZzJOfkwCs+Gkw7EoZR7ZQgJ8ma+9586n4tT4cI8DEhBSZsWMjrCt8dxKg==";

    let context = Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("Run echo".to_string()),
                timestamp: 100,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: pipe_id.to_string(),
                    name: "echo".to_string(),
                    arguments: serde_json::Map::new(),
                    arguments_error: None,
                    thought_signature: None,
                })],
                api: "openai-responses".to_string(),
                provider: "openai".to_string(),
                model: "gpt-5.2-codex".to_string(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 200,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: pipe_id.to_string(),
                tool_name: "echo".to_string(),
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text: "hello".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                timestamp: 300,
                duration_ms: None,
                usage: None,
            }),
        ],
        tools: None,
    };

    let req = build_openai_request(&model, &context, &StreamOptions::default());
    let messages = req["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 3);

    let assistant_tc = &messages[1]["tool_calls"][0];
    let normalized_id = assistant_tc["id"].as_str().unwrap();
    assert!(normalized_id.len() <= 40, "Normalized ID must be <= 40 chars, got {}", normalized_id.len());
    assert!(normalized_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

    // Matching tool result in message 2 must use the same normalized ID
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], normalized_id);
}

#[test]
fn test_normalize_openai_tool_call_id_non_ascii_utf8_truncation() {
    let model = test_model();
    // 39 ASCII characters + 4-byte UTF-8 character U+1F980 (bytes 39..43) + additional characters
    let mut foreign_id = "a".repeat(39);
    foreign_id.push('\u{1F980}');
    foreign_id.push_str("extra_tail_after_40_chars");

    // Prior to fix, &id[..40] panicked with: byte index 40 is not a char boundary; it is inside U+1F980
    let normalized = normalize_openai_tool_call_id(&foreign_id, &model);
    // Long ids are truncated to 40 chars with a hash suffix to avoid collisions.
    assert_eq!(normalized.chars().count(), 40);
    assert!(normalized.starts_with(&"a".repeat(30)));
    assert!(normalized.contains('_'));
}

#[test]
fn openai_sse_updates_partial_tool_arguments_incrementally() {
    let model = test_model();
    let mut state = OpenAiStreamState::new(&model);
    let mut events = Vec::new();

    // Chunk 1: Tool call start with initial partial argument chunk
    let chunk1 = serde_json::json!({
        "id": "chatcmpl-test",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_123",
                    "type": "function",
                    "function": {
                        "name": "search",
                        "arguments": r#"{"query":"hel"#
                    }
                }]
            }
        }]
    })
    .to_string();

    state.process_chunk_into(&chunk1, &mut events);

    // Find the ToolCallDelta event
    let delta1 = events.iter().find(|ev| matches!(ev, AssistantMessageEvent::ToolCallDelta { .. }));
    assert!(delta1.is_some(), "Expected ToolCallDelta event from initial chunk");
    match delta1.unwrap() {
        AssistantMessageEvent::ToolCallDelta {
            content_index,
            delta,
            partial,
        } => {
            assert_eq!(*content_index, 0);
            assert_eq!(delta, r#"{"query":"hel"#);
            assert!(partial.content.is_empty());
            match &state.output.content[0] {
                AssistantContentBlock::ToolCall(tc) => {
                    assert!(
                        tc.arguments.is_empty(),
                        "deferred streaming must leave tc.arguments empty mid-stream"
                    );
                }
                _ => panic!("Expected ToolCall at index 0"),
            }
        }
        _ => unreachable!(),
    }

    events.clear();

    // Chunk 2: Second delta completing the JSON argument
    let chunk2 = serde_json::json!({
        "id": "chatcmpl-test",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "function": {
                        "arguments": r#"lo"}"#
                    }
                }]
            }
        }]
    })
    .to_string();

    state.process_chunk_into(&chunk2, &mut events);
    let delta2 = events.iter().find(|ev| matches!(ev, AssistantMessageEvent::ToolCallDelta { .. }));
    assert!(delta2.is_some(), "Expected ToolCallDelta event from second chunk");
    match delta2.unwrap() {
        AssistantMessageEvent::ToolCallDelta {
            content_index,
            delta,
            partial,
        } => {
            assert_eq!(*content_index, 0);
            assert_eq!(delta, r#"lo"}"#);
            assert!(partial.content.is_empty());
            match &state.output.content[0] {
                AssistantContentBlock::ToolCall(tc) => {
                    assert!(
                        tc.arguments.is_empty(),
                        "deferred streaming must leave tc.arguments empty before ToolCallEnd"
                    );
                }
                _ => panic!("Expected ToolCall at index 0"),
            }
        }
        _ => unreachable!(),
    }

    events.clear();
    let final_msg = state.finish_into(&mut events);
    let end_ev = events
        .iter()
        .find(|ev| matches!(ev, AssistantMessageEvent::ToolCallEnd { .. }))
        .expect("Expected ToolCallEnd on finish");
    match end_ev {
        AssistantMessageEvent::ToolCallEnd {
            content_index,
            tool_call,
            ..
        } => {
            assert_eq!(*content_index, 0);
            assert_eq!(tool_call.arguments_error, None);
            assert_eq!(
                tool_call.arguments.get("query").and_then(|v| v.as_str()),
                Some("hello")
            );
        }
        _ => unreachable!(),
    }
    match &final_msg.content[0] {
        AssistantContentBlock::ToolCall(tc) => {
            assert_eq!(
                tc.arguments.get("query").and_then(|v| v.as_str()),
                Some("hello")
            );
        }
        _ => panic!("Expected ToolCall at index 0"),
    }
}

#[test]
fn test_openai_error_chunk() {
    let model = test_model();
    let (sender, _stream) = create_event_stream();
    let chunks = vec![
        serde_json::json!({
            "error": {
                "message": "Rate limit exceeded: 500 requests per minute",
                "type": "requests",
                "code": "rate_limit_exceeded"
            }
        })
        .to_string(),
    ];
    let sse_events: Vec<SseEvent> = chunks
        .into_iter()
        .map(|data| SseEvent {
            event: None,
            data,
        })
        .collect();

    let result = process_openai_sse_events(&model, &sse_events, &sender);
    assert_eq!(result.stop_reason, StopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("Rate limit exceeded: 500 requests per minute")
    );
}

#[test]
fn test_openrouter_reasoning_request_fields() {
    let mut model = test_model();
    model.provider = "openrouter".to_string();
    model.id = "anthropic/claude-sonnet-4.5".to_string();
    model.reasoning = true;
    let ctx = Context::default();

    let opts_high = StreamOptions {
        reasoning: Some(ThinkingLevel::High),
        ..Default::default()
    };
    let req_high = build_openai_request(&model, &ctx, &opts_high);
    assert_eq!(req_high["reasoning"], serde_json::json!({ "effort": "high" }));
    assert!(req_high.get("reasoning_effort").is_none());

    let opts_off = StreamOptions {
        reasoning: Some(ThinkingLevel::Off),
        ..Default::default()
    };
    let req_off = build_openai_request(&model, &ctx, &opts_off);
    assert_eq!(req_off["reasoning"], serde_json::json!({ "enabled": false }));
    assert!(req_off.get("reasoning_effort").is_none());

    // Non-OpenRouter providers retain `reasoning_effort`
    model.provider = "openai".to_string();
    model.id = "o3".to_string();
    let req_o3 = build_openai_request(&model, &ctx, &opts_high);
    assert_eq!(req_o3["reasoning_effort"], serde_json::json!("high"));
    assert!(req_o3.get("reasoning").is_none());
}

#[test]
fn openai_url_defaults_empty_and_handles_trailing_slash() {
    assert_eq!(
        openai_chat_completions_url(""),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        openai_chat_completions_url("https://api.openai.com/v1/chat/completions/"),
        "https://api.openai.com/v1/chat/completions"
    );
}

#[test]
fn openai_moves_tool_images_out_of_tool_role_into_user_message() {
    let model = test_model();
    let context = Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("Read image".to_string()),
                timestamp: 1,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: "call_img_1".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::Map::new(),
                    arguments_error: None,
                    thought_signature: None,
                })],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 2,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call_img_1".to_string(),
                tool_name: "read".to_string(),
                content: vec![ToolResultContentBlock::Image(ImageContent {
                    mime_type: "image/png".to_string(),
                    data: "aGVsbG8=".to_string(),
                })],
                details: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
                usage: None,
            }),
        ],
        tools: None,
    };

    let req = build_openai_request(&model, &context, &StreamOptions::default());
    let msgs = req["messages"].as_array().expect("messages array");
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[2]["role"], "tool");
    assert!(msgs[2]["content"].is_string());
    assert_eq!(msgs[3]["role"], "user");
    assert_eq!(msgs[3]["content"][0]["type"], "image_url");
    assert_eq!(
        msgs[3]["content"][0]["image_url"]["url"],
        "data:image/png;base64,aGVsbG8="
    );
}

#[test]
fn openai_null_error_empty_tool_calls_empty_id_and_multi_block_delta() {
    let model = test_model();
    let mut state = OpenAiStreamState::new(&model);
    let mut events = Vec::new();

    for chunk in [
        serde_json::json!({
            "id": "chatcmpl-1",
            "error": null,
            "usage": null,
            "choices": [{
                "index": 0,
                "delta": { "content": "Hello ", "tool_calls": [] }
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "delta": { "content": "world", "tool_calls": [] }
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_keep_me",
                        "function": { "name": "ping", "arguments": "{\"a\":" }
                    }]
                }
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "",
                        "function": { "arguments": "1}" }
                    }]
                }
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            "usage": {
                "prompt_tokens": u64::MAX,
                "completion_tokens": 5,
                "prompt_tokens_details": { "cached_tokens": 0 }
            }
        }),
    ] {
        state.process_chunk_into(&chunk.to_string(), &mut events);
    }

    let delta = events
        .iter()
        .rfind(|ev| matches!(ev, AssistantMessageEvent::ToolCallDelta { .. }))
        .expect("ToolCallDelta emitted");
    match delta {
        AssistantMessageEvent::ToolCallDelta {
            content_index,
            partial,
            ..
        } => {
            assert_eq!(*content_index, 1);
            assert!(partial.content.is_empty());
            assert_eq!(state.output.content.len(), 2);
            assert!(matches!(state.output.content[0], AssistantContentBlock::Text(_)));
        }
        _ => unreachable!(),
    }

    let final_msg = state.finish_into(&mut events);
    assert_eq!(final_msg.stop_reason, StopReason::ToolUse);
    assert_eq!(final_msg.error_message, None);
    assert_eq!(final_msg.usage.total_tokens, u64::MAX);
    assert_eq!(final_msg.content.len(), 2);
    match &final_msg.content[0] {
        AssistantContentBlock::Text(t) => assert_eq!(t.text, "Hello world"),
        other => panic!("Expected single merged Text block, got {other:?}"),
    }
    match &final_msg.content[1] {
        AssistantContentBlock::ToolCall(tc) => {
            assert_eq!(tc.id, "call_keep_me");
            assert_eq!(tc.arguments["a"], 1);
        }
        other => panic!("Expected ToolCall block, got {other:?}"),
    }
}

#[test]
fn openai_url_preserves_query_params() {
    assert_eq!(
        openai_chat_completions_url("https://proxy.example.com/v1?api-version=2024"),
        "https://proxy.example.com/v1/chat/completions?api-version=2024"
    );
    assert_eq!(
        openai_chat_completions_url(
            "https://proxy.example.com/v1/chat/completions/?api-version=2024"
        ),
        "https://proxy.example.com/v1/chat/completions?api-version=2024"
    );
}

#[test]
fn openai_ignores_chunks_after_terminal_error_and_preserves_stop_reason() {
    let model = test_model();
    let mut state = OpenAiStreamState::new(&model);
    let mut events = Vec::new();

    state.process_chunk_into(
        &serde_json::json!({ "error": { "message": "Rate limit exceeded" } }).to_string(),
        &mut events,
    );
    let len_after_error = events.len();
    assert!(matches!(
        events.last(),
        Some(AssistantMessageEvent::Error {
            reason: StopReason::Error,
            ..
        })
    ));

    state.process_chunk_into(
        &serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": { "content": "trailing" },
                "finish_reason": "stop"
            }]
        })
        .to_string(),
        &mut events,
    );
    state.process_chunk_into("[DONE]", &mut events);

    assert_eq!(events.len(), len_after_error);
    assert_eq!(state.output.stop_reason, StopReason::Error);
    assert_eq!(
        state.output.error_message.as_deref(),
        Some("Rate limit exceeded")
    );

    // Even before `[DONE]` triggers `done = true`, a subsequent `finish_reason` cannot overwrite `Refusal`.
    let mut filter_state = OpenAiStreamState::new(&model);
    let mut filter_events = Vec::new();
    filter_state.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "content_filter" }]
        })
        .to_string(),
        &mut filter_events,
    );
    filter_state.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        })
        .to_string(),
        &mut filter_events,
    );
    filter_state.process_chunk_into("[DONE]", &mut filter_events);
    assert_eq!(filter_state.output.stop_reason, StopReason::Refusal);
}

#[test]
fn openai_only_sends_reasoning_effort_when_supported() {
    let ctx = Context::default();
    let opts = StreamOptions {
        reasoning: Some(ThinkingLevel::High),
        ..Default::default()
    };

    for unsupported_provider in ["deepseek", "xai", "together", "fireworks"] {
        let mut m = test_model();
        m.provider = unsupported_provider.to_string();
        m.id = "custom-reasoning-model".to_string();
        m.reasoning = true;
        let req = build_openai_request(&m, &ctx, &opts);
        assert!(
            req.get("reasoning_effort").is_none(),
            "provider '{unsupported_provider}' must not receive reasoning_effort: {req}"
        );
        assert!(
            req.get("reasoning").is_none(),
            "provider '{unsupported_provider}' must not receive reasoning: {req}"
        );
    }

    for supported_provider in ["openai", "openai-codex", "openai-chatgpt"] {
        let mut m = test_model();
        m.provider = supported_provider.to_string();
        m.id = "o3".to_string();
        m.reasoning = true;
        let req = build_openai_request(&m, &ctx, &opts);
        assert_eq!(
            req["reasoning_effort"], "high",
            "provider '{supported_provider}' should receive reasoning_effort"
        );
    }
}

#[test]
fn openai_preserves_thinking_as_reasoning_content_when_expected() {
    let mut model = test_model();
    model.provider = "deepseek".to_string();
    model.id = "deepseek-reasoner".to_string();
    model.reasoning = true;

    let context = Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("Solve it".to_string()),
                timestamp: 1,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "Step 1: check constraints".to_string(),
                        thinking_signature: None,
                        redacted: None,
                    }),
                    AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_ds_1".to_string(),
                        name: "calc".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    }),
                ],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 2,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call_ds_1".to_string(),
                tool_name: "calc".to_string(),
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text: "42".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
                usage: None,
            }),
        ],
        tools: None,
    };

    let req = build_openai_request(&model, &context, &StreamOptions::default());
    let msgs = req["messages"].as_array().expect("messages array");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(
        msgs[1]["reasoning_content"], "Step 1: check constraints",
        "deepseek-reasoner must preserve Thinking as reasoning_content: {req}"
    );
}

#[test]
fn openai_honors_compat_supports_temperature_on_reasoning_model() {
    let mut model = test_model();
    model.id = "o3-custom".to_string();
    model.reasoning = true;
    model.compat = Some(ModelCompat {
        supports_temperature: Some(true),
        ..Default::default()
    });
    let opts = StreamOptions {
        temperature: Some(0.6),
        ..Default::default()
    };
    let req = build_openai_request(&model, &Context::default(), &opts);
    assert_eq!(req["temperature"], 0.6);

    // Explicit false suppresses temperature even on non-reasoning models.
    model.reasoning = false;
    model.id = "gpt-4o".to_string();
    model.compat = Some(ModelCompat {
        supports_temperature: Some(false),
        ..Default::default()
    });
    let req_disabled = build_openai_request(&model, &Context::default(), &opts);
    assert!(req_disabled.get("temperature").is_none());
}

#[test]
fn openai_chat_gates_cache_params_by_host_provider_and_model() {
    for id in ["gpt-6.2-sol", "gpt-4.1", "gpt-4.1-mini", "gpt-6-astra"] {
        let model = crate::catalog::resolve_model("openai", Some(id)).expect(id);
        let opts = StreamOptions {
            session_id: Some("sess-chat-1".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };
        let req = build_openai_request(&model, &Context::default(), &opts);
        assert_eq!(req["prompt_cache_key"], "sess-chat-1", "model={id}");
        assert_eq!(req["prompt_cache_retention"], "24h", "model={id}");
    }

    // Non-24h builtin (gpt-4o) emits key only, not 24h retention.
    let gpt4o = test_model();
    let req_4o = build_openai_request(
        &gpt4o,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-4o".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert_eq!(req_4o["prompt_cache_key"], "sess-4o");
    assert!(req_4o.get("prompt_cache_retention").is_none());

    // Custom/discovered gpt-5.1-codex on openai-codex with empty base_url gets both.
    let codex_oauth = Model {
        id: "gpt-5.1-codex".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai-codex".to_string(),
        base_url: String::new(),
        ..Default::default()
    };
    let req_oauth = build_openai_request(
        &codex_oauth,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-oauth".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert_eq!(req_oauth["prompt_cache_key"], "sess-oauth");
    assert_eq!(req_oauth["prompt_cache_retention"], "24h");

    // CacheRetention::None suppresses both fields.
    let req_none = build_openai_request(
        &codex_oauth,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-oauth".to_string()),
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        },
    );
    assert!(req_none.get("prompt_cache_key").is_none());
    assert!(req_none.get("prompt_cache_retention").is_none());

    // Third-party & local proxy endpoints skip both unless explicitly opted in.
    for (provider, base_url) in [
        ("groq", "https://api.groq.com/openai/v1"),
        ("openrouter", "https://openrouter.ai/api/v1"),
        ("openai", "http://localhost:11434/v1"),
    ] {
        let third_party = Model {
            id: "gpt-5".to_string(),
            api: "openai-completions".to_string(),
            provider: provider.to_string(),
            base_url: base_url.to_string(),
            ..Default::default()
        };
        let req = build_openai_request(
            &third_party,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-proxy".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert!(
            req.get("prompt_cache_key").is_none(),
            "must omit prompt_cache_key for {provider} ({base_url})"
        );
        assert!(
            req.get("prompt_cache_retention").is_none(),
            "must omit prompt_cache_retention for {provider} ({base_url})"
        );
    }

    // Explicit ModelCompat opt-in overrides custom host restriction; explicit false suppresses.
    let opted_in_proxy = Model {
        id: "custom-model".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        base_url: "https://proxy.example.com/v1".to_string(),
        compat: Some(ModelCompat {
            supports_prompt_cache_key: Some(true),
            supports_long_cache_retention: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let req_opt_in = build_openai_request(
        &opted_in_proxy,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-opt-in".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert_eq!(req_opt_in["prompt_cache_key"], "sess-opt-in");
    assert_eq!(req_opt_in["prompt_cache_retention"], "24h");

    let opted_out_official = Model {
        compat: Some(ModelCompat {
            supports_prompt_cache_key: Some(false),
            ..Default::default()
        }),
        ..gpt4o
    };
    let req_opt_out = build_openai_request(
        &opted_out_official,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-opt-out".to_string()),
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
    );
    assert!(req_opt_out.get("prompt_cache_key").is_none());

    // session_id = None with CacheRetention::Long still emits prompt_cache_retention: "24h".
    let gpt5 = crate::catalog::resolve_model("openai", Some("gpt-6.2-sol")).expect("gpt-6.2-sol");
    let req_no_sid = build_openai_request(
        &gpt5,
        &Context::default(),
        &StreamOptions {
            session_id: None,
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert!(req_no_sid.get("prompt_cache_key").is_none());
    assert_eq!(req_no_sid["prompt_cache_retention"], "24h");

    // CacheRetention::Short on gpt-5 emits prompt_cache_key without 24h retention.
    let req_short = build_openai_request(
        &gpt5,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-short".to_string()),
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
    );
    assert_eq!(req_short["prompt_cache_key"], "sess-short");
    assert!(req_short.get("prompt_cache_retention").is_none());

    // openai-chatgpt provider on official host emits cache params; compat=false suppresses 24h.
    let chatgpt = Model {
        id: "gpt-5".to_string(),
        api: "openai-responses".to_string(),
        provider: "openai-chatgpt".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        compat: Some(ModelCompat {
            supports_long_cache_retention: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let req_chatgpt = crate::openai_responses::build_openai_responses_request(
        &chatgpt,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-chatgpt".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert_eq!(req_chatgpt["prompt_cache_key"], "sess-chatgpt");
    assert!(req_chatgpt.get("prompt_cache_retention").is_none());

    // ChatGPT OAuth endpoint on chatgpt.com still receives prompt_cache_key without manual compat.
    let chatgpt_web = Model {
        id: "gpt-5.3-codex".to_string(),
        api: "openai-responses".to_string(),
        provider: "openai-chatgpt".to_string(),
        base_url: "https://chatgpt.com/backend-api/codex".to_string(),
        ..Default::default()
    };
    let req_chatgpt_web = build_openai_request(
        &chatgpt_web,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-chatgpt-web".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert_eq!(req_chatgpt_web["prompt_cache_key"], "sess-chatgpt-web");
    assert!(req_chatgpt_web.get("prompt_cache_retention").is_none());

    // Azure with explicit supports_prompt_cache_key=Some(true) and empty base_url must NOT emit 24h retention.
    let azure_opt_in = Model {
        id: "gpt-5".to_string(),
        api: "azure-openai-responses".to_string(),
        provider: "azure-openai-responses".to_string(),
        base_url: String::new(),
        compat: Some(ModelCompat {
            supports_prompt_cache_key: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let req_azure_opt = crate::openai_responses::build_openai_responses_request(
        &azure_opt_in,
        &Context::default(),
        &StreamOptions {
            session_id: Some("sess-az".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    assert_eq!(req_azure_opt["prompt_cache_key"], "sess-az");
    assert!(req_azure_opt.get("prompt_cache_retention").is_none());
}

#[test]
fn openrouter_anthropic_injects_cache_control_and_deepseek_stream_preserves_cache_read() {
    let or_claude = crate::catalog::resolve_model("openrouter", Some("anthropic/claude-sonnet-5.5"))
        .expect("openrouter claude");
    let ctx = Context {
        system_prompt: Some("System rules".to_string()),
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Hello".to_string()),
            timestamp: 1,
        })],
        tools: None,
    };
    let req = build_openai_request(
        &or_claude,
        &ctx,
        &StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
    );
    let msgs = req["messages"].as_array().expect("messages");
    assert_eq!(
        msgs[0]["content"][0]["cache_control"],
        serde_json::json!({ "type": "ephemeral" })
    );
    assert_eq!(
        msgs[1]["content"][0]["cache_control"],
        serde_json::json!({ "type": "ephemeral" })
    );

    let ds = crate::catalog::resolve_model("deepseek", Some("deepseek-flash")).expect("deepseek");
    let (sender, _stream) = create_event_stream();
    let events = vec![
        SseEvent {
            event: None,
            data: serde_json::json!({
                "choices": [{ "delta": { "content": "ok" }, "finish_reason": null }],
                "usage": {
                    "prompt_tokens": 1000,
                    "prompt_cache_hit_tokens": 800,
                    "completion_tokens": 10
                }
            })
            .to_string(),
        },
        SseEvent {
            event: None,
            data: serde_json::json!({
                "choices": [{ "delta": {}, "finish_reason": "stop" }],
                "usage": {
                    "completion_tokens": 25
                }
            })
            .to_string(),
        },
    ];
    let result = process_openai_sse_events(&ds, &events, &sender);
    assert_eq!(result.usage.cache_read, 800);
    assert_eq!(result.usage.input, 200);
    assert_eq!(result.usage.output, 25);
}

#[test]
fn gpt_6_plus_gets_24h_cache_and_extended_and_none_effort() {
    let ctx = Context::default();
    for id in ["gpt-6-sol", "gpt-6.2-astra", "gpt-7-future"] {
        let model = Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1_050_000,
            max_tokens: 128_000,
            headers: None,
            compat: None,
            thinking_level_map: None,
            tier: None,
        };
        let req_xhigh = build_openai_request(
            &model,
            &ctx,
            &StreamOptions {
                session_id: Some("sess-1".to_string()),
                cache_retention: Some(CacheRetention::Long),
                reasoning: Some(ThinkingLevel::Xhigh),
                ..Default::default()
            },
        );
        assert_eq!(req_xhigh["prompt_cache_retention"], "24h", "{id} 24h cache");
        assert_eq!(req_xhigh["reasoning_effort"], "xhigh", "{id} xhigh effort");

        let req_max = build_openai_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Max),
                ..Default::default()
            },
        );
        assert_eq!(req_max["reasoning_effort"], "max", "{id} max effort");
    }

    let sol = Model {
        id: "gpt-6.2-sol".to_string(),
        name: "GPT-6.2 Sol".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        reasoning: true,
        ..Default::default()
    };
    let req_off = build_openai_request(
        &sol,
        &ctx,
        &StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            ..Default::default()
        },
    );
    assert_eq!(req_off["reasoning_effort"], "none");
}

#[test]
fn openai_case_insensitive_id_trim_model_prefix_thinking_close_and_cache_control() {
    // 1. Case-insensitive provider normalization & sanitization without pipe
    let mut m = test_model();
    m.provider = "OpenAI".to_string();
    let norm = normalize_openai_tool_call_id("call:bad/id", &m);
    assert_eq!(norm, "call_bad_id");

    // 2. Prefix/uppercase o3 suppresses temperature
    m.id = "OpenAI/o3-mini".to_string();
    m.reasoning = false;
    let ctx = Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage {
            content: UserContent::Blocks(vec![
                UserContentBlock::Text(TextContent {
                    text: "look".to_string(),
                    text_signature: None,
                }),
                UserContentBlock::Image(ImageContent {
                    data: "AAAA".to_string(),
                    mime_type: "image/png".to_string(),
                }),
            ]),
            timestamp: 1,
        })],
        tools: None,
    };
    let req_o3 = build_openai_request(
        &m,
        &ctx,
        &StreamOptions {
            temperature: Some(0.5),
            ..Default::default()
        },
    );
    assert!(req_o3.get("temperature").is_none());

    // 3. OpenRouter Anthropic cache_control attaches to last text part, not trailing image_url
    let mut or = test_model();
    or.provider = "openrouter".to_string();
    or.id = "anthropic/claude-sonnet-4".to_string();
    or.input = vec!["text".to_string(), "image".to_string()];
    let req_or = build_openai_request(
        &or,
        &ctx,
        &StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
    );
    let parts = req_or["messages"][0]["content"].as_array().unwrap();
    assert!(parts[0].get("cache_control").is_some(), "text block must get cache_control");
    assert!(parts[1].get("cache_control").is_none(), "image_url block must not get cache_control");

    // 4. Thinking after text closes active text block; repeated function.name is not concatenated
    let mut state = OpenAiStreamState::new(&m);
    let mut out = Vec::new();
    state.process_chunk_into(
        &serde_json::json!({ "choices": [{ "delta": { "content": "hi" } }] }).to_string(),
        &mut out,
    );
    state.process_chunk_into(
        &serde_json::json!({ "choices": [{ "delta": { "reasoning_content": "hmm" } }] }).to_string(),
        &mut out,
    );
    assert!(
        out.iter().any(|e| matches!(e, AssistantMessageEvent::TextEnd { content_index: 0, .. })),
        "TextEnd must fire before ThinkingStart"
    );
    state.process_chunk_into(
        &serde_json::json!({
            "choices": [{
                "delta": { "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": "read", "arguments": "{" } }] }
            }]
        }).to_string(),
        &mut out,
    );
    state.process_chunk_into(
        &serde_json::json!({
            "choices": [{
                "delta": { "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": "read", "arguments": "}" } }] }
            }]
        }).to_string(),
        &mut out,
    );
    let done = state.finish_into(&mut out);
    assert_eq!(done.tool_calls()[0].name, "read");
}

#[test]
fn distinct_tool_id_same_index_opens_new_slot_max_tokens_non_openai_and_rededuct_usage() {
    let mut state = OpenAiStreamState::new(&test_model());
    let mut out = Vec::new();
    state.process_chunk_into(
        &serde_json::json!({
            "choices": [{
                "delta": { "tool_calls": [{ "index": 0, "id": "call_1", "function": { "name": "read", "arguments": "{\"a\":1}" } }] }
            }]
        })
        .to_string(),
        &mut out,
    );
    state.process_chunk_into(
        &serde_json::json!({
            "choices": [{
                "delta": { "tool_calls": [{ "index": 0, "id": "call_2", "function": { "name": "bash", "arguments": "{\"b\":2}" } }] }
            }]
        })
        .to_string(),
        &mut out,
    );
    let msg = state.finish_into(&mut out);
    assert_eq!(msg.tool_calls().len(), 2, "distinct id at same index must not clobber first tool call");
    assert_eq!(msg.tool_calls()[0].id, "call_1");
    assert_eq!(msg.tool_calls()[1].id, "call_2");

    let mut ds = test_model();
    ds.provider = "deepseek".to_string();
    ds.id = "deepseek-reasoner".to_string();
    ds.reasoning = true;
    let ds_req = build_openai_request(
        &ds,
        &Context::default(),
        &StreamOptions {
            max_tokens: Some(1024),
            ..Default::default()
        },
    );
    assert_eq!(ds_req["max_tokens"], 1024);
    assert!(ds_req.get("max_completion_tokens").is_none());

    let mut usage_state = OpenAiStreamState::new(&test_model());
    let mut u_out = Vec::new();
    usage_state.process_chunk_into(
        &serde_json::json!({ "usage": { "prompt_tokens": 100, "completion_tokens": 10 } }).to_string(),
        &mut u_out,
    );
    usage_state.process_chunk_into(
        &serde_json::json!({ "usage": { "prompt_tokens_details": { "cached_tokens": 40 } } }).to_string(),
        &mut u_out,
    );
    let u_done = usage_state.finish_into(&mut u_out);
    assert_eq!(u_done.usage.cache_read, 40);
    assert_eq!(u_done.usage.input, 60);
}

#[test]
fn batch2_openrouter_cache_host_guard_tool_choice_and_gpt5_tokens() {
    let mut or_claude = test_model();
    or_claude.provider = "openrouter".to_string();
    or_claude.id = "anthropic/claude-sonnet-4.5".to_string();
    or_claude.base_url = "https://openrouter.ai/api/v1".to_string();
    let ctx = Context {
        system_prompt: Some("System rules".to_string()),
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: "c1".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::Map::new(),
                    arguments_error: None,
                    thought_signature: None,
                })],
                api: or_claude.api.clone(),
                provider: or_claude.provider.clone(),
                model: or_claude.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 2,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text: "ok".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
                usage: None,
            }),
        ],
        tools: Some(vec![ToolDefinition {
            name: "read".to_string(),
            description: "read".to_string(),
            parameters: serde_json::json!({"type": "object"}),
            input_examples: Vec::new(),
        }]),
    };
    let req_or = build_openai_request(
        &or_claude,
        &ctx,
        &StreamOptions {
            tool_choice: Some(ToolChoice::None),
            ..Default::default()
        },
    );
    assert!(req_or["tools"][0]["cache_control"].is_object());
    assert!(req_or["messages"][3]["content"][0]["cache_control"].is_object());
    assert_eq!(req_or["tool_choice"], "none");

    let mut proxy_gpt5 = test_model();
    proxy_gpt5.id = "gpt-5".to_string();
    proxy_gpt5.reasoning = false;
    proxy_gpt5.base_url = "https://proxy.example.com/v1".to_string();
    proxy_gpt5.compat = Some(ModelCompat {
        supports_long_cache_retention: Some(true),
        ..Default::default()
    });
    let req_proxy = build_openai_request(
        &proxy_gpt5,
        &ctx,
        &StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            max_tokens: Some(512),
            ..Default::default()
        },
    );
    assert!(req_proxy.get("prompt_cache_retention").is_none());
    assert_eq!(req_proxy["max_completion_tokens"], 512);

    // GPT-5.1/Codex effort gating, whitespace affinity fallback, and OpenRouter system cache
    let mut gpt51 = test_model();
    gpt51.id = "gpt-5.1".to_string();
    gpt51.reasoning = true;
    assert_eq!(openai_reasoning_effort_value(&gpt51, ThinkingLevel::Off).as_deref(), Some("none"));
    assert_eq!(openai_reasoning_effort_value(&gpt51, ThinkingLevel::Minimal).as_deref(), Some("low"));
    let mut codex52 = test_model();
    codex52.id = "gpt-5.2-codex".to_string();
    codex52.reasoning = true;
    assert_eq!(openai_reasoning_effort_value(&codex52, ThinkingLevel::Off), None);
    assert_eq!(openai_reasoning_effort_value(&codex52, ThinkingLevel::Minimal).as_deref(), Some("low"));
    let mut gpt5_plain = test_model();
    gpt5_plain.id = "gpt-5".to_string();
    gpt5_plain.reasoning = true;
    assert_eq!(openai_reasoning_effort_value(&gpt5_plain, ThinkingLevel::Minimal).as_deref(), Some("minimal"));

    let req_affinity = build_openai_request(
        &test_model(),
        &ctx,
        &StreamOptions {
            cache_affinity_id: Some("   ".to_string()),
            session_id: Some("sess-fallback".to_string()),
            ..Default::default()
        },
    );
    assert!(req_affinity["prompt_cache_key"].as_str().is_some_and(|s| !s.is_empty()));

    let ctx_mid_sys = Context {
        system_prompt: Some("Lead sys".to_string()),
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("u".to_string()),
                timestamp: 1,
            }),
            Message::System(SystemMessage {
                content: "Mid sys".to_string(),
                timestamp: 2,
            }),
            Message::System(SystemMessage {
                content: "   ".to_string(),
                timestamp: 3,
            }),
        ],
        tools: None,
    };
    let req_or_sys = build_openai_request(&or_claude, &ctx_mid_sys, &StreamOptions::default());
    assert!(req_or_sys["messages"][0]["content"][0]["cache_control"].is_object());
    assert_eq!(req_or_sys["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn review_fixes_openrouter_merge_null_fallbacks_developer_host_and_object_args() {
    // 1. OpenRouter multi-chunk reasoning_details merges by (type, index) + handles JSON null fallbacks
    let or_model = crate::catalog::resolve_model("openrouter", Some("anthropic/claude-sonnet-5.5")).unwrap();
    let mut st = OpenAiStreamState::new(&or_model);
    let mut events = Vec::new();
    st.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": {
                "reasoning_content": null,
                "reasoning": "",
                "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "Step 1 " }]
            } }]
        }).to_string(),
        &mut events,
    );
    st.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": {
                "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "done", "signature": "sig_final" }]
            } }]
        }).to_string(),
        &mut events,
    );
    st.process_chunk_into(
        &serde_json::json!({
            "choices": [{
                "delta": { "content": "ok", "tool_calls": [{ "index": 0, "id": "call_1", "function": { "name": "read", "arguments": { "path": "a.rs" } } }] },
                "finish_reason": "tool_calls"
            }]
        }).to_string(),
        &mut events,
    );
    let msg = st.finish_into(&mut events);
    let sig_val: Vec<serde_json::Value> = match &msg.content[0] {
        AssistantContentBlock::Thinking(th) => serde_json::from_str(th.thinking_signature.as_deref().unwrap()).unwrap(),
        other => panic!("expected thinking, got {other:?}"),
    };
    assert_eq!(sig_val.len(), 1);
    assert_eq!(sig_val[0]["text"], "Step 1 done");
    assert_eq!(sig_val[0]["signature"], "sig_final");

    // Replay skips duplicate reasoning_content when reasoning_details present
    let ctx_replay = Context {
        system_prompt: None,
        messages: vec![Message::Assistant(msg.clone())],
        tools: None,
    };
    let req_or = build_openai_request(&or_model, &ctx_replay, &StreamOptions::default());
    assert_eq!(req_or["messages"][0]["reasoning_details"].as_array().unwrap().len(), 1);
    assert!(req_or["messages"][0].get("reasoning_content").is_none());

    // 2. Object-typed arguments on active tool call use replace instead of concat
    let mut st_obj = OpenAiStreamState::new(&test_model());
    let mut ev_obj = Vec::new();
    st_obj.process_chunk_into(
        &serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read", "arguments": {}}}]}}]}).to_string(),
        &mut ev_obj,
    );
    st_obj.process_chunk_into(
        &serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": {"path": "b.rs"}}}]}, "finish_reason": "tool_calls"}]}).to_string(),
        &mut ev_obj,
    );
    let obj_msg = st_obj.finish_into(&mut ev_obj);
    match &obj_msg.content[0] {
        AssistantContentBlock::ToolCall(tc) => {
            assert!(tc.arguments_error.is_none());
            assert_eq!(tc.arguments.get("path"), Some(&serde_json::json!("b.rs")));
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }

    // 3. Official OpenAI reasoning emits developer role, custom proxy does not
    let mut oa = test_model();
    oa.id = "o3".to_string();
    oa.reasoning = true;
    let ctx_sys = Context { system_prompt: Some("rules".to_string()), messages: vec![], tools: None };
    assert_eq!(build_openai_request(&oa, &ctx_sys, &StreamOptions::default())["messages"][0]["role"], "developer");
    oa.base_url = "http://localhost:11434/v1".to_string();
    assert_eq!(build_openai_request(&oa, &ctx_sys, &StreamOptions::default())["messages"][0]["role"], "system");

    // 4. grok-3-mini maps Medium to high
    let grok_mini = crate::catalog::resolve_model("xai", Some("grok-3-mini")).unwrap();
    let req_grok = build_openai_request(
        &grok_mini,
        &Context::default(),
        &StreamOptions { reasoning: Some(ThinkingLevel::Medium), ..Default::default() },
    );
    assert_eq!(req_grok["reasoning_effort"], "high");

    // 5. GPT-5.2 Max stays xhigh (does not downgrade to high), GPT-5.0 Minimal maps to minimal
    let mut gpt52 = test_model();
    gpt52.id = "gpt-5.2".to_string();
    gpt52.reasoning = true;
    assert_eq!(openai_reasoning_effort_value(&gpt52, ThinkingLevel::Max).as_deref(), Some("xhigh"));
    let mut gpt50 = test_model();
    gpt50.id = "gpt-5.0".to_string();
    gpt50.reasoning = true;
    assert_eq!(openai_reasoning_effort_value(&gpt50, ThinkingLevel::Minimal).as_deref(), Some("minimal"));

    // 6. Empty string finish_reason does not mark stream terminal prematurely
    let mut st_empty_fr = OpenAiStreamState::new(&test_model());
    let mut ev_empty_fr = Vec::new();
    st_empty_fr.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"content":"hi"},"finish_reason":""}]}).to_string(),
        &mut ev_empty_fr,
    );
    assert!(!st_empty_fr.received_terminal);
}

#[test]
fn openai_late_tool_id_indexless_routing_and_encrypted_reasoning_details() {
    // 1. Late-arriving real ID updates synthesized ID without collision or split
    let mut st_late = OpenAiStreamState::new(&test_model());
    let mut ev_late = Vec::new();
    st_late.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{\"path\":"}}]}}]}).to_string(),
        &mut ev_late,
    );
    st_late.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_real_1","function":{"arguments":"\"a.rs\"}"}}]}}]}).to_string(),
        &mut ev_late,
    );
    let msg_late = st_late.finish_into(&mut ev_late);
    assert_eq!(msg_late.content.len(), 1);
    match &msg_late.content[0] {
        AssistantContentBlock::ToolCall(tc) => {
            assert_eq!(tc.id, "call_real_1");
            assert_eq!(tc.name, "read");
            assert_eq!(tc.arguments.get("path"), Some(&serde_json::json!("a.rs")));
            assert!(tc.arguments_error.is_none());
        }
        other => panic!("expected single ToolCall, got {other:?}"),
    }

    // 2. Two index-less/id-less tool calls with empty args or distinct names stay separate
    let mut st_multi = OpenAiStreamState::new(&test_model());
    let mut ev_multi = Vec::new();
    st_multi.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"ping","arguments":""}},{"function":{"name":"read","arguments":"{\"x\":1}"}}]}}]}).to_string(),
        &mut ev_multi,
    );
    let msg_multi = st_multi.finish_into(&mut ev_multi);
    assert_eq!(msg_multi.content.len(), 2);

    // 3. Encrypted-only OpenRouter reasoning_details without prior Thinking block is preserved on finish
    let mut st_enc = OpenAiStreamState::new(&test_model());
    let mut ev_enc = Vec::new();
    st_enc.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"opaque-blob"}]}}]}).to_string(),
        &mut ev_enc,
    );
    let msg_enc = st_enc.finish_into(&mut ev_enc);
    assert_eq!(msg_enc.content.len(), 1);
    match &msg_enc.content[0] {
        AssistantContentBlock::Thinking(th) => {
            assert_eq!(th.redacted, Some(true));
            assert!(th.thinking_signature.as_deref().unwrap_or("").contains("opaque-blob"));
        }
        other => panic!("expected redacted Thinking block, got {other:?}"),
    }
}

fn make_openrouter_reasoning_ctx(model: &Model) -> Context {
    Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Text("q1".to_string()),
                timestamp: 1,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "old thought".to_string(),
                        thinking_signature: Some(
                            r#"[{"type":"reasoning.text","text":"old"}]"#.to_string(),
                        ),
                        redacted: None,
                    }),
                    AssistantContentBlock::Text(TextContent {
                        text: "a1".to_string(),
                        text_signature: None,
                    }),
                ],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 2,
            }),
            Message::User(UserMessage {
                content: UserContent::Text("q2".to_string()),
                timestamp: 3,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "new thought".to_string(),
                        thinking_signature: Some(
                            r#"[{"type":"reasoning.text","text":"new"}]"#.to_string(),
                        ),
                        redacted: None,
                    }),
                    AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_1".to_string(),
                        name: "read".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    }),
                ],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 4,
            }),
        ],
        tools: None,
    }
}

#[test]
fn openrouter_deepseek_omits_historical_reasoning_details_outside_active_turn() {
    for model_id in [
        "deepseek/deepseek-r1",
        "qwen/qwen3-235b-a22b",
        "moonshotai/kimi-k2-thinking",
    ] {
        let mut model = test_model();
        model.provider = "openrouter".to_string();
        model.id = model_id.to_string();
        model.base_url = "https://openrouter.ai/api/v1".to_string();
        model.reasoning = true;

        let ctx = make_openrouter_reasoning_ctx(&model);
        let req = build_openai_request(&model, &ctx, &StreamOptions::default());

        assert!(
            req["messages"][1].get("reasoning_details").is_none(),
            "{model_id}: historical assistant turn must omit reasoning_details: {}",
            req["messages"][1]
        );
        assert!(
            req["messages"][3]["reasoning_details"].is_array(),
            "{model_id}: active-turn assistant message must keep reasoning_details: {}",
            req["messages"][3]
        );
    }
}

#[test]
fn openrouter_anthropic_and_gemini3_preserve_historical_reasoning_details_across_turns() {
    for model_id in ["anthropic/claude-sonnet-4", "google/gemini-3-pro-preview"] {
        let mut model = test_model();
        model.provider = "openrouter".to_string();
        model.id = model_id.to_string();
        model.base_url = "https://openrouter.ai/api/v1".to_string();
        model.reasoning = true;

        let ctx = make_openrouter_reasoning_ctx(&model);
        let req = build_openai_request(&model, &ctx, &StreamOptions::default());

        assert!(
            req["messages"][1]["reasoning_details"].is_array(),
            "{model_id}: historical assistant turn must retain reasoning_details: {}",
            req["messages"][1]
        );
        assert!(
            req["messages"][3]["reasoning_details"].is_array(),
            "{model_id}: active-turn assistant message must retain reasoning_details: {}",
            req["messages"][3]
        );
    }
}

fn count_cache_control_blocks(val: &serde_json::Value) -> usize {
    match val {
        serde_json::Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(count_cache_control_blocks).sum::<usize>()
        }
        serde_json::Value::Array(arr) => arr.iter().map(count_cache_control_blocks).sum(),
        _ => 0,
    }
}

#[test]
fn openrouter_anthropic_compaction_keeps_cache_control_on_static_system_prompt() {
    let mut model = test_model();
    model.provider = "openrouter".to_string();
    model.id = "anthropic/claude-sonnet-4".to_string();
    model.base_url = "https://openrouter.ai/api/v1".to_string();

    let ctx = Context {
        system_prompt: Some("static prompt".to_string()),
        messages: vec![
            Message::System(SystemMessage {
                content: "compaction summary".to_string(),
                timestamp: 1,
            }),
            Message::User(UserMessage {
                content: UserContent::Text("u1".to_string()),
                timestamp: 2,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::Text(TextContent {
                    text: "a1".to_string(),
                    text_signature: None,
                })],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 3,
            }),
            Message::User(UserMessage {
                content: UserContent::Text("u2".to_string()),
                timestamp: 4,
            }),
        ],
        tools: Some(vec![ToolDefinition {
            name: "read".to_string(),
            description: "read".to_string(),
            parameters: serde_json::json!({"type": "object"}),
            input_examples: Vec::new(),
        }]),
    };

    let req = build_openai_request(
        &model,
        &ctx,
        &StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
    );

    assert!(
        req["messages"][0]["content"][0]["cache_control"].is_object(),
        "messages[0] static system prompt must carry cache_control: {}",
        req["messages"][0]
    );
    assert_eq!(
        count_cache_control_blocks(&req["messages"][1]),
        0,
        "messages[1] compaction summary must not steal the static system breakpoint: {}",
        req["messages"][1]
    );
    let total_cc = count_cache_control_blocks(&req["tools"])
        + count_cache_control_blocks(&req["messages"]);
    assert!(
        total_cc <= 4,
        "total cache_control blocks across tools + messages must be <= 4, got {total_cc}"
    );
}

#[test]
fn format_openai_tool_error_text_preserves_existing_markers_and_defaults_empty() {
    assert_eq!(
        format_openai_tool_error_text(String::new()),
        "Error: tool execution failed"
    );
    assert_eq!(
        format_openai_tool_error_text("   ".to_string()),
        "Error: tool execution failed"
    );
    assert_eq!(
        format_openai_tool_error_text("No result provided".to_string()),
        "No result provided"
    );
    assert_eq!(
        format_openai_tool_error_text("Error: boom".to_string()),
        "Error: boom"
    );
    assert_eq!(
        format_openai_tool_error_text("[Error] boom".to_string()),
        "[Error] boom"
    );
    assert_eq!(
        format_openai_tool_error_text("disk full".to_string()),
        "Error: disk full"
    );
}

#[test]
fn build_openai_request_ref_matches_build_openai_request() {
    let model = Model {
        id: "gpt-4o".to_string(),
        name: "GPT-4o".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        ..Default::default()
    };
    let ctx = Context {
        system_prompt: Some("System rules".to_string()),
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("hello".to_string()),
            timestamp: 1,
        })],
        tools: Some(vec![ToolDefinition {
            name: "read".to_string(),
            description: "Read file".to_string(),
            parameters: serde_json::json!({"type": "object"}),
            input_examples: Vec::new(),
        }]),
    };
    let opts = StreamOptions {
        temperature: Some(0.2),
        max_tokens: Some(1024),
        ..Default::default()
    };
    assert_eq!(
        build_openai_request_ref(&model, ContextRef::from(&ctx), &opts),
        build_openai_request(&model, &ctx, &opts)
    );
}

#[test]
fn dc_openai_revised_prompt_clears_stale_cached_tokens() {
    let model = Model {
        id: "gpt-4o".to_string(),
        name: "GPT-4o".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        ..Default::default()
    };
    let mut st = OpenAiStreamState::new(&model);
    let mut out = Vec::new();
    st.process_chunk_into(
        &serde_json::json!({
            "usage": {
                "prompt_tokens": 14,
                "prompt_tokens_details": { "cached_tokens": 4, "cache_write_tokens": 2 }
            }
        })
        .to_string(),
        &mut out,
    );
    assert_eq!(st.output.usage.input, 8);
    assert_eq!(st.output.usage.cache_read, 4);
    assert_eq!(st.output.usage.cache_write, 2);

    st.process_chunk_into(
        &serde_json::json!({
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 5
            }
        })
        .to_string(),
        &mut out,
    );
    assert_eq!(st.output.usage.input, 20);
    assert_eq!(st.output.usage.cache_read, 0);
    assert_eq!(st.output.usage.cache_write, 0);
    assert_eq!(st.output.usage.output, 5);

    // Same-total revised details object must clear omitted sub-fields.
    st.process_chunk_into(
        &serde_json::json!({
            "usage": {
                "prompt_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 6, "cache_write_tokens": 3 }
            }
        })
        .to_string(),
        &mut out,
    );
    assert_eq!(st.output.usage.input, 11);
    assert_eq!(st.output.usage.cache_read, 6);
    assert_eq!(st.output.usage.cache_write, 3);

    st.process_chunk_into(
        &serde_json::json!({
            "usage": {
                "prompt_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 2 }
            }
        })
        .to_string(),
        &mut out,
    );
    assert_eq!(st.output.usage.input, 18);
    assert_eq!(st.output.usage.cache_read, 2);
    assert_eq!(st.output.usage.cache_write, 0);
}

#[test]
fn openai_review_fixes_ids_reasoning_details_refusal_urls_and_edge_cases() {
    let model = test_model();
    // 1. normalize_openai_tool_call_id never returns empty and preserves item hash across providers.
    let mut groq = test_model();
    groq.provider = "groq".to_string();
    let empty_call_long_item = format!("|{}", "x".repeat(50));
    let norm_empty_call = normalize_openai_tool_call_id(&empty_call_long_item, &groq);
    assert!(!norm_empty_call.is_empty() && norm_empty_call.len() <= 40);
    assert!(!normalize_openai_tool_call_id("", &groq).is_empty());
    let shared = "c".repeat(35);
    assert_ne!(
        normalize_openai_tool_call_id(&format!("{shared}|item_a"), &groq),
        normalize_openai_tool_call_id(&format!("{shared}|item_b"), &groq)
    );
    assert_eq!(normalize_openai_tool_call_id("call:bad/id", &groq), "call_bad_id");

    // 2. merge_openrouter_reasoning_details does not clobber untagged encrypted blocks or distinct ids.
    let mut acc = Vec::new();
    merge_openrouter_reasoning_details(
        &mut acc,
        &[
            serde_json::json!({ "type": "reasoning.encrypted", "data": "cipher1" }),
            serde_json::json!({ "type": "reasoning.encrypted", "data": "cipher2" }),
            serde_json::json!({ "type": "reasoning.text", "index": 0, "id": "a", "text": "one" }),
            serde_json::json!({ "type": "reasoning.text", "index": 0, "id": "b", "text": "two" }),
        ],
    );
    assert_eq!(acc.len(), 4);

    // 3. delta.refusal sets StopReason::Refusal without mirroring into text content; content_filter stops trailing content.
    let mut st_ref = OpenAiStreamState::new(&model);
    let mut ev_ref = Vec::new();
    st_ref.process_chunk_into(
        &serde_json::json!({
            "usage": { "prompt_tokens": 12, "completion_tokens": 3 },
            "choices": [{ "delta": { "refusal": "Cannot comply" } }]
        })
        .to_string(),
        &mut ev_ref,
    );
    match ev_ref.first() {
        Some(AssistantMessageEvent::Start { partial }) => assert_eq!(partial.usage.input, 12),
        other => panic!("expected Start with usage, got {other:?}"),
    }
    let msg_ref = st_ref.finish_into(&mut ev_ref);
    assert_eq!(msg_ref.stop_reason, StopReason::Refusal);
    assert_eq!(msg_ref.error_message.as_deref(), Some("Cannot comply"));
    assert!(msg_ref.text_content().is_empty());

    let mut st_cf = OpenAiStreamState::new(&model);
    let mut ev_cf = Vec::new();
    st_cf.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "content": "ok" }, "finish_reason": "content_filter" }]
        })
        .to_string(),
        &mut ev_cf,
    );
    st_cf.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "content": " trailing" } }]
        })
        .to_string(),
        &mut ev_cf,
    );
    let msg_cf = st_cf.finish_into(&mut ev_cf);
    assert_eq!(msg_cf.stop_reason, StopReason::Refusal);
    match &msg_cf.content[0] {
        AssistantContentBlock::Text(t) => assert_eq!(t.text, "ok"),
        other => panic!("expected text, got {other:?}"),
    }

    let mut st_cf_ref = OpenAiStreamState::new(&model);
    let mut ev_cf_ref = Vec::new();
    st_cf_ref.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "refusal": "Policy blocked" }, "finish_reason": "content_filter" }]
        })
        .to_string(),
        &mut ev_cf_ref,
    );
    let msg_cf_ref = st_cf_ref.finish_into(&mut ev_cf_ref);
    assert_eq!(msg_cf_ref.stop_reason, StopReason::Refusal);
    assert_eq!(msg_cf_ref.error_message.as_deref(), Some("Policy blocked"));
    assert!(msg_cf_ref.text_content().is_empty());

    let mut st_ref_then_cf = OpenAiStreamState::new(&model);
    let mut ev_rtc = Vec::new();
    st_ref_then_cf.process_chunk_into(
        &serde_json::json!({ "choices": [{ "delta": { "refusal": "Policy" } }] }).to_string(),
        &mut ev_rtc,
    );
    st_ref_then_cf.process_chunk_into(
        &serde_json::json!({ "choices": [{ "delta": {}, "finish_reason": "content_filter" }] }).to_string(),
        &mut ev_rtc,
    );
    st_ref_then_cf.process_chunk_into(
        &serde_json::json!({ "choices": [{ "delta": { "content": " trailing" } }] }).to_string(),
        &mut ev_rtc,
    );
    let msg_rtc = st_ref_then_cf.finish_into(&mut ev_rtc);
    assert_eq!(msg_rtc.stop_reason, StopReason::Refusal);
    assert_eq!(msg_rtc.error_message.as_deref(), Some("Policy"));
    assert!(!msg_rtc.text_content().contains("Policy"));
    assert!(!msg_rtc.text_content().contains("trailing"));

    // 4. Empty error string falls back to top-level message / default; plain-text event: error preserved.
    let mut st_err = OpenAiStreamState::new(&model);
    let mut ev_err = Vec::new();
    st_err.process_chunk_into(r#"{"error":"","message":"gateway down"}"#, &mut ev_err);
    assert_eq!(st_err.finish_into(&mut ev_err).error_message.as_deref(), Some("gateway down"));

    let mut st_sse_err = OpenAiStreamState::new(&model);
    let mut ev_sse_err = Vec::new();
    st_sse_err.process_sse_event(
        &SseEvent {
            event: Some("error".to_string()),
            data: "502 Bad Gateway".to_string(),
        },
        &mut ev_sse_err,
    );
    assert_eq!(st_sse_err.finish_into(&mut ev_sse_err).error_message.as_deref(), Some("502 Bad Gateway"));

    // 5. URL without /v1 on official host adds /v1.
    assert_eq!(
        openai_chat_completions_url("https://api.openai.com"),
        "https://api.openai.com/v1/chat/completions"
    );

    // 6. Tool call without index/id merges after empty initial arguments.
    let mut st_tc = OpenAiStreamState::new(&model);
    let mut ev_tc = Vec::new();
    st_tc.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"read","arguments":""}}]}}]}).to_string(),
        &mut ev_tc,
    );
    st_tc.process_chunk_into(
        &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]}}]}).to_string(),
        &mut ev_tc,
    );
    let tc_msg = st_tc.finish_into(&mut ev_tc);
    assert_eq!(tc_msg.content.len(), 1);

    // 7. OpenRouter cross-model reasoning_details are not replayed; claude-2 does not get 1h cache.
    let mut or_claude = crate::catalog::resolve_model("openrouter", Some("anthropic/claude-sonnet-5.5")).unwrap();
    let other_ctx = Context {
        system_prompt: None,
        messages: vec![Message::Assistant(AssistantMessage {
            content: vec![AssistantContentBlock::Thinking(ThinkingContent {
                thinking: "old".to_string(),
                thinking_signature: Some(r#"[{"type":"reasoning.encrypted","data":"abc"}]"#.to_string()),
                redacted: None,
            })],
            api: or_claude.api.clone(),
            provider: "openrouter".to_string(),
            model: "google/gemini-3-pro-preview".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: 1,
        })],
        tools: None,
    };
    let req_cross = build_openai_request(&or_claude, &other_ctx, &StreamOptions::default());
    assert!(req_cross["messages"].as_array().unwrap().is_empty());
    or_claude.id = "anthropic/claude-2".to_string();
    assert_eq!(
        openrouter_anthropic_cache_control(
            &or_claude,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            }
        ),
        Some(serde_json::json!({ "type": "ephemeral" }))
    );

    // 8. ToolResult with image immediately before User merges into one user message.
    let ctx_img = Context {
        system_prompt: None,
        messages: vec![
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: "c1".to_string(),
                    name: "shot".to_string(),
                    arguments: serde_json::Map::new(),
                    arguments_error: None,
                    thought_signature: None,
                })],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: 0,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "shot".to_string(),
                content: vec![ToolResultContentBlock::Image(ImageContent {
                    data: "AAAA".to_string(),
                    mime_type: "image/png".to_string(),
                })],
                details: None,
                is_error: false,
                timestamp: 1,
                duration_ms: None,
                usage: None,
            }),
            Message::User(UserMessage {
                content: UserContent::Text("describe it".to_string()),
                timestamp: 2,
            }),
        ],
        tools: None,
    };
    let req_img = build_openai_request(&model, &ctx_img, &StreamOptions::default());
    let msgs = req_img["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["role"], "assistant");
    assert_eq!(msgs[1]["role"], "tool");
    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);

    // 9. expects_reasoning_content excludes deepseek-chat; prompt_tokens_details: null clears stale cache.
    let mut ds = test_model();
    ds.provider = "deepseek".to_string();
    ds.id = "deepseek-chat".to_string();
    assert!(!expects_reasoning_content(&ds));
    ds.id = "deepseek-reasoner".to_string();
    assert!(expects_reasoning_content(&ds));

    let mut st_null = OpenAiStreamState::new(&model);
    let mut ev_null = Vec::new();
    st_null.process_chunk_into(
        r#"{"usage":{"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":4}}}"#,
        &mut ev_null,
    );
    st_null.process_chunk_into(
        r#"{"usage":{"prompt_tokens":10,"prompt_tokens_details":null}}"#,
        &mut ev_null,
    );
    assert_eq!(st_null.output.usage.cache_read, 0);
    assert_eq!(st_null.output.usage.input, 10);

    // 10. GPT-5.1+ Off ("none") preserves temperature; empty UserContent::Text is omitted.
    let mut gpt51 = test_model();
    gpt51.id = "gpt-5.1".to_string();
    gpt51.reasoning = true;
    let req_51 = build_openai_request(
        &gpt51,
        &Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text(String::new()),
                timestamp: 1,
            })],
            tools: None,
        },
        &StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            temperature: Some(0.5),
            ..Default::default()
        },
    );
    assert_eq!(req_51["reasoning_effort"], "none");
    assert_eq!(req_51["temperature"], 0.5);
    assert!(req_51["messages"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn openai_stream_sends_affinity_protects_accept_and_redacts_invalid_url() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.unwrap_or(0);
        let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.shutdown().await;
    });

    let mut model = test_model();
    model.base_url = format!("http://{addr}/v1");
    model.headers = Some(HashMap::from([("accept".to_string(), "text/plain".to_string())]));
    let provider = OpenAiCompletionsProvider::default();
    let opts = StreamOptions {
        api_key: Some("sk-test-secret-123".to_string()),
        session_id: Some("sess-affinity-1".to_string()),
        ..Default::default()
    };
    let mut stream = provider.stream(
        &model,
        &Context::default(),
        &opts,
        tokio_util::sync::CancellationToken::new(),
    );
    let msg = stream.collect_final_message().await.unwrap();
    assert_eq!(msg.stop_reason, StopReason::Error);
    assert!(msg.error_message.as_deref().unwrap_or("").contains("prematurely"));
    let req_raw = rx.await.unwrap().to_ascii_lowercase();
    assert!(req_raw.contains("x-session-affinity: sess-affinity-1"), "{req_raw}");
    assert!(req_raw.contains("accept: text/event-stream"), "{req_raw}");

    // Invalid URL containing api_key in path must redact secret.
    let mut bad_model = test_model();
    bad_model.base_url = "http://169.254.169.254/sk-test-secret-123/v1".to_string();
    let mut err_stream = provider.stream(
        &bad_model,
        &Context::default(),
        &opts,
        tokio_util::sync::CancellationToken::new(),
    );
    let err_msg = err_stream.collect_final_message().await.unwrap();
    assert_eq!(err_msg.stop_reason, StopReason::Error);
    let err_text = err_msg.error_message.unwrap_or_default();
    assert!(!err_text.contains("sk-test-secret-123"), "secret leaked: {err_text}");
}

#[test]
fn openai_tool_args_overflow_survives_shorter_object_delta() {
    let model = test_model();
    let mut st = OpenAiStreamState::new(&model);
    let mut ev = Vec::new();
    st.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call_1", "function": { "name": "write", "arguments": "" } }] } }]
        })
        .to_string(),
        &mut ev,
    );
    let chunk = serde_json::json!({
        "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "a".repeat(1024 * 1024) } }] } }]
    })
    .to_string();
    for _ in 0..17 {
        st.process_chunk_into(&chunk, &mut ev);
    }
    st.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": {} } }] } }]
        })
        .to_string(),
        &mut ev,
    );
    let msg = st.finish_into(&mut ev);
    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    match msg.content.first() {
        Some(AssistantContentBlock::ToolCall(tc)) => {
            assert!(tc.arguments.is_empty());
            assert!(
                tc.arguments_error
                    .as_deref()
                    .is_some_and(|m| m.contains("exceeded maximum size")),
                "expected overflow error on tc.arguments_error, got {:?}",
                tc.arguments_error
            );
        }
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[test]
fn openai_wave3_fixes_reasoning_effort_thinking_replay_and_refusal_redaction() {
    // 1. OpenRouter GPT-6+ Max maps to "xhigh" (not downgraded to "high").
    let mut or_gpt6 = test_model();
    or_gpt6.provider = "openrouter".to_string();
    or_gpt6.id = "openai/gpt-6".to_string();
    or_gpt6.reasoning = true;
    let req_or = build_openai_request(
        &or_gpt6,
        &Context::default(),
        &StreamOptions {
            reasoning: Some(ThinkingLevel::Max),
            ..Default::default()
        },
    );
    assert_eq!(req_or["reasoning"]["effort"], "xhigh");

    // 2. thinking_level_map["low"] = "off" normalizes to "none".
    let mut mapped = test_model();
    mapped.reasoning = true;
    mapped.thinking_level_map =
        Some(HashMap::from([("low".to_string(), Some("off".to_string()))]));
    assert_eq!(
        openai_reasoning_effort_value(&mapped, ThinkingLevel::Low).as_deref(),
        Some("none")
    );

    // 3. supports_reasoning_effort includes "openai-responses".
    let mut resp_prov = test_model();
    resp_prov.provider = "openai-responses".to_string();
    assert!(supports_reasoning_effort(&resp_prov));

    // 4. Unsupported provider does not leak temperature via effort_is_none.
    let mut unsupported = test_model();
    unsupported.provider = "custom-gateway".to_string();
    unsupported.id = "gpt-5.1".to_string();
    unsupported.reasoning = true;
    let req_unsup = build_openai_request(
        &unsupported,
        &Context::default(),
        &StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            temperature: Some(0.5),
            ..Default::default()
        },
    );
    assert!(req_unsup.get("reasoning_effort").is_none());
    assert!(req_unsup.get("temperature").is_none(), "{req_unsup}");

    // 5. Cross-model and redacted thinking must not replay into reasoning_content.
    let mut ds = test_model();
    ds.provider = "deepseek".to_string();
    ds.id = "deepseek-reasoner".to_string();
    ds.reasoning = true;
    let replay_ctx = Context {
        system_prompt: None,
        messages: vec![
            Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "foreign".to_string(),
                        thinking_signature: None,
                        redacted: None,
                    }),
                    AssistantContentBlock::Text(TextContent {
                        text: "ok".to_string(),
                        text_signature: None,
                    }),
                ],
                api: ds.api.clone(),
                provider: "anthropic".to_string(),
                model: "claude-opus-4-6".to_string(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 1,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "[Reasoning redacted]".to_string(),
                        thinking_signature: None,
                        redacted: Some(true),
                    }),
                    AssistantContentBlock::Text(TextContent {
                        text: "ok2".to_string(),
                        text_signature: None,
                    }),
                ],
                api: ds.api.clone(),
                provider: ds.provider.clone(),
                model: ds.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 2,
            }),
        ],
        tools: None,
    };
    let req_ds = build_openai_request(&ds, &replay_ctx, &StreamOptions::default());
    for m in req_ds["messages"].as_array().unwrap() {
        assert!(m.get("reasoning_content").is_none(), "{m}");
    }

    // 6. Multi-chunk delta.refusal redacts split secrets; event: error without "error" key fails stream.
    let mut st_ref = OpenAiStreamState::new(&test_model());
    st_ref.set_secrets(vec!["REFUSAL_TOK_99".to_string()]);
    let mut ev_ref = Vec::new();
    st_ref.process_chunk_into(
        r#"{"choices":[{"delta":{"refusal":"denied REFUSAL_TOK_99 password=fo"}}]}"#,
        &mut ev_ref,
    );
    st_ref.process_chunk_into(
        r#"{"choices":[{"delta":{"refusal":"obar"}}]}"#,
        &mut ev_ref,
    );
    let msg_ref = st_ref.finish_into(&mut ev_ref);
    assert_eq!(msg_ref.stop_reason, StopReason::Refusal);
    let err_txt = msg_ref.error_message.clone().unwrap_or_default();
    assert!(!err_txt.contains("REFUSAL_TOK_99"), "{err_txt}");
    assert!(!err_txt.contains("obar"), "split secret tail leaked: {err_txt}");
    assert!(!msg_ref.text_content().contains("REFUSAL_TOK_99"), "{:?}", msg_ref.content);
    assert!(!msg_ref.text_content().contains("obar"), "{:?}", msg_ref.content);
    assert!(
        !ev_ref.iter().any(|e| matches!(e, AssistantMessageEvent::TextDelta { .. })),
        "delta.refusal must not emit TextDelta: {ev_ref:?}"
    );

    let mut st_ev_err = OpenAiStreamState::new(&test_model());
    let mut ev_ev_err = Vec::new();
    st_ev_err.process_sse_event(
        &SseEvent {
            event: Some("error".to_string()),
            data: r#"{"message":"proxy timeout"}"#.to_string(),
        },
        &mut ev_ev_err,
    );
    let msg_ev_err = st_ev_err.finish_into(&mut ev_ev_err);
    assert_eq!(msg_ev_err.stop_reason, StopReason::Error);
    assert_eq!(msg_ev_err.error_message.as_deref(), Some("proxy timeout"));

    // 7. Fatal non-Refusal error after refusal delta keeps fatal error_message; empty event: error uses default;
    //    usize::MAX index followed by omitted index does not panic or collide with slot 0.
    let mut st_abort = OpenAiStreamState::new(&test_model());
    let mut ev_abort = Vec::new();
    st_abort.process_chunk_into(
        r#"{"choices":[{"delta":{"refusal":"partial refusal"}}]}"#,
        &mut ev_abort,
    );
    st_abort.mark_aborted("Request was cancelled");
    let msg_abort = st_abort.finish_into(&mut ev_abort);
    assert_eq!(msg_abort.stop_reason, StopReason::Aborted);
    assert_eq!(msg_abort.error_message.as_deref(), Some("Request was cancelled"));

    let mut st_empty_err = OpenAiStreamState::new(&test_model());
    let mut ev_empty_err = Vec::new();
    st_empty_err.process_sse_event(
        &SseEvent {
            event: Some("error".to_string()),
            data: String::new(),
        },
        &mut ev_empty_err,
    );
    let msg_empty_err = st_empty_err.finish_into(&mut ev_empty_err);
    assert_eq!(msg_empty_err.stop_reason, StopReason::Error);
    assert_eq!(msg_empty_err.error_message.as_deref(), Some("OpenAI API error"));

    let mut st_max_idx = OpenAiStreamState::new(&test_model());
    let mut ev_max_idx = Vec::new();
    st_max_idx.process_chunk_into(
        &format!(
            r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":{},"id":"c_max","function":{{"name":"read","arguments":"{{}}"}}}}]}}}}]}}"#,
            u64::MAX
        ),
        &mut ev_max_idx,
    );
    st_max_idx.process_chunk_into(
        r#"{"choices":[{"delta":{"tool_calls":[{"id":"c_next","function":{"name":"write","arguments":"{}"}}]}}]}"#,
        &mut ev_max_idx,
    );
    let msg_max = st_max_idx.finish_into(&mut ev_max_idx);
    assert_eq!(msg_max.content.len(), 2);
}

#[test]
fn openai_thinking_level_map_case_disabled_and_non_off_null_suppression() {
    let mut m = test_model();
    m.reasoning = true;
    m.thinking_level_map = Some(HashMap::from([
        ("LOW".to_string(), Some("disabled".to_string())),
        ("High".to_string(), None),
        ("Medium".to_string(), Some("   ".to_string())),
    ]));
    assert_eq!(
        openai_reasoning_effort_value(&m, ThinkingLevel::Low).as_deref(),
        Some("none")
    );
    assert_eq!(openai_reasoning_effort_value(&m, ThinkingLevel::High), None);
    assert_eq!(openai_reasoning_effort_value(&m, ThinkingLevel::Medium), None);

    let req_high = build_openai_request(
        &m,
        &Context::default(),
        &StreamOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        },
    );
    assert!(req_high.get("reasoning_effort").is_none(), "{req_high}");
    let req_med = build_openai_request(
        &m,
        &Context::default(),
        &StreamOptions {
            reasoning: Some(ThinkingLevel::Medium),
            ..Default::default()
        },
    );
    assert!(req_med.get("reasoning_effort").is_none(), "{req_med}");
}

#[tokio::test]
async fn openai_chunked_sse_tool_calls_cache_usage_429_and_eof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_chunks(status: &str, chunks: Vec<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(header.as_bytes()).await;
            for chunk in chunks {
                let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                let _ = socket.write_all(frame.as_bytes()).await;
                let _ = socket.flush().await;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/v1")
    }

    let provider = OpenAiCompletionsProvider::default();
    let opts = StreamOptions {
        api_key: Some("sk-test-chunked".into()),
        max_retries: Some(0),
        ..Default::default()
    };

    // 1. Chunked tool-call streaming (no duplicates) + cache usage present.
    let url = serve_chunks(
        "200 OK",
        vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"total_tokens\":120,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\n",
            "data: [DONE]\n\n",
        ],
    )
    .await;
    let mut model = test_model();
    model.base_url = url;
    let msg = provider
        .stream(&model, &Context::default(), &opts, tokio_util::sync::CancellationToken::new())
        .collect_final_message()
        .await
        .unwrap();
    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    assert_eq!(msg.tool_calls().len(), 1);
    assert_eq!(msg.tool_calls()[0].id, "call_1");
    assert_eq!(msg.tool_calls()[0].arguments["path"], "a.rs");
    assert_eq!(msg.usage.input, 60);
    assert_eq!(msg.usage.cache_read, 40);
    assert_eq!(msg.usage.output, 20);

    // 2. Cache usage absent -> cache_read stays 0 and input stays full prompt_tokens.
    let url_no_cache = serve_chunks(
        "200 OK",
        vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":5,\"total_tokens\":55}}\n\n",
            "data: [DONE]\n\n",
        ],
    )
    .await;
    model.base_url = url_no_cache;
    let msg_no_cache = provider
        .stream(&model, &Context::default(), &opts, tokio_util::sync::CancellationToken::new())
        .collect_final_message()
        .await
        .unwrap();
    assert_eq!(msg_no_cache.stop_reason, StopReason::Stop);
    assert_eq!(msg_no_cache.usage.input, 50);
    assert_eq!(msg_no_cache.usage.cache_read, 0);

    // 3. HTTP 429 before stream open: max_retries=0 sends 1 request; max_retries=5 clamps to default 3 (4 requests).
    async fn serve_429() -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_srv = count.clone();
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_srv = stop.clone();
        let handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            for _ in 0..16 {
                tokio::select! {
                    _ = stop_srv.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _)) = accepted else { break; };
                        let Ok(Ok(n)) = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            socket.read(&mut buf),
                        ).await else { continue; };
                        if n == 0 {
                            continue;
                        }
                        count_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = r#"{"error":{"message":"rate limited"}}"#;
                        let resp = format!(
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After-Ms: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.shutdown().await;
                    }
                }
            }
        });
        (format!("http://{addr}/v1"), count, stop, handle)
    }

    let (url_429, count_429, stop_429, srv_429) = serve_429().await;
    model.base_url = url_429;
    let err_429 = provider
        .stream(&model, &Context::default(), &opts, tokio_util::sync::CancellationToken::new())
        .collect_final_message()
        .await
        .unwrap();
    assert_eq!(err_429.stop_reason, StopReason::Error);
    assert!(
        err_429.error_message.as_deref().unwrap_or("").contains("429"),
        "{:?}",
        err_429.error_message
    );
    assert_eq!(count_429.load(std::sync::atomic::Ordering::SeqCst), 1);
    stop_429.cancel();
    srv_429.await.unwrap();

    let (url_429_cap, count_429_cap, stop_429_cap, srv_429_cap) = serve_429().await;
    model.base_url = url_429_cap;
    let opts_retry_5 = StreamOptions {
        max_retries: Some(5),
        ..opts.clone()
    };
    let err_429_cap = provider
        .stream(
            &model,
            &Context::default(),
            &opts_retry_5,
            tokio_util::sync::CancellationToken::new(),
        )
        .collect_final_message()
        .await
        .unwrap();
    assert_eq!(err_429_cap.stop_reason, StopReason::Error);
    assert!(
        err_429_cap.error_message.as_deref().unwrap_or("").contains("429"),
        "{:?}",
        err_429_cap.error_message
    );
    assert_eq!(count_429_cap.load(std::sync::atomic::Ordering::SeqCst), 4);
    stop_429_cap.cancel();
    srv_429_cap.await.unwrap();

    // 4. Mid-stream EOF drop after partial tool call.
    let url_eof = serve_chunks(
        "200 OK",
        vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_drop\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
        ],
    )
    .await;
    model.base_url = url_eof;
    let msg_eof = provider
        .stream(&model, &Context::default(), &opts, tokio_util::sync::CancellationToken::new())
        .collect_final_message()
        .await
        .unwrap();
    assert_eq!(msg_eof.stop_reason, StopReason::Error);
    assert!(
        msg_eof.error_message.as_deref().unwrap_or("").contains("prematurely"),
        "{:?}",
        msg_eof.error_message
    );
}

#[test]
fn openai_stream_caps_overflow_suppression_and_lazy_reasoning_details() {
    let model = test_model();

    // 1. Cumulative byte cap fails closed.
    let mut st_bytes = OpenAiStreamState::new(&model);
    let mut ev_bytes = Vec::new();
    let chunk_half = "a".repeat(crate::sse_driver::MAX_STREAM_CONTENT_BYTES / 2);
    st_bytes.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "reasoning_content": chunk_half } }]
        })
        .to_string(),
        &mut ev_bytes,
    );
    st_bytes.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "content": format!("{chunk_half}!") } }]
        })
        .to_string(),
        &mut ev_bytes,
    );
    let msg_bytes = st_bytes.finish_into(&mut ev_bytes);
    assert_eq!(msg_bytes.stop_reason, StopReason::Error);
    assert!(
        msg_bytes.error_message.as_deref().unwrap_or("").contains("16 MiB"),
        "{:?}",
        msg_bytes.error_message
    );

    // 2. Block/open-slot cap fails closed at 4,097th tool call.
    let mut st_blocks = OpenAiStreamState::new(&model);
    let mut ev_blocks = Vec::new();
    for i in 0..=crate::sse_driver::MAX_STREAM_CONTENT_BLOCKS {
        st_blocks.process_chunk_into(
            &serde_json::json!({
                "choices": [{ "delta": { "tool_calls": [{ "index": i, "id": format!("c_{i}"), "function": { "name": "f", "arguments": "" } }] } }]
            })
            .to_string(),
            &mut ev_blocks,
        );
    }
    let msg_blocks = st_blocks.finish_into(&mut ev_blocks);
    assert_eq!(msg_blocks.stop_reason, StopReason::Error);
    assert!(
        msg_blocks.error_message.as_deref().unwrap_or("").contains("4096"),
        "{:?}",
        msg_blocks.error_message
    );

    // 3. ToolCallDelta suppressed once ToolCallArgumentsStream overflows.
    let mut st_ov = OpenAiStreamState::new(&model);
    let mut ev_ov = Vec::new();
    let big_arg = "x".repeat(crate::sse_driver::MAX_STREAM_CONTENT_BYTES + 16);
    st_ov.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call_ov", "function": { "name": "f", "arguments": big_arg } }] } }]
        })
        .to_string(),
        &mut ev_ov,
    );
    st_ov.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "trailing_after_overflow" } }] } }]
        })
        .to_string(),
        &mut ev_ov,
    );
    assert!(
        !ev_ov.iter().any(|e| matches!(e, AssistantMessageEvent::ToolCallDelta { .. })),
        "ToolCallDelta must be suppressed after overflow"
    );
    let msg_ov = st_ov.finish_into(&mut ev_ov);
    match &msg_ov.content[0] {
        AssistantContentBlock::ToolCall(tc) => assert!(tc.arguments_error.is_some()),
        other => panic!("expected tool call, got {other:?}"),
    }

    // 4. Trailing signature-only reasoning_details merge in memory and serialize once on finish.
    let mut st_rd = OpenAiStreamState::new(&model);
    let mut ev_rd = Vec::new();
    st_rd.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "part1 " }] } }]
        })
        .to_string(),
        &mut ev_rd,
    );
    st_rd.process_chunk_into(
        &serde_json::json!({ "choices": [{ "delta": { "content": "answer" } }] }).to_string(),
        &mut ev_rd,
    );
    st_rd.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "reasoning_details": [{ "type": "reasoning.text", "index": 0, "signature": "sig_1" }] } }]
        })
        .to_string(),
        &mut ev_rd,
    );
    st_rd.process_chunk_into(
        &serde_json::json!({
            "choices": [{ "delta": { "reasoning_details": [{ "type": "reasoning.text", "index": 0, "signature": "sig_2" }] } }]
        })
        .to_string(),
        &mut ev_rd,
    );
    let msg_rd = st_rd.finish_into(&mut ev_rd);
    match &msg_rd.content[0] {
        AssistantContentBlock::Thinking(tc) => {
            let parsed: Vec<serde_json::Value> =
                serde_json::from_str(tc.thinking_signature.as_deref().unwrap()).unwrap();
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0]["text"], "part1 ");
            assert_eq!(parsed[0]["signature"], "sig_2");
        }
        other => panic!("expected thinking, got {other:?}"),
    }
}
