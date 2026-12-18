use super::*;

#[tokio::test]
async fn chat_completions_streams_end_to_end() {
    let (base, seen) = serve(sse_script(
        &[
            json!({"model": "m-1-2026", "choices": [{"delta": {"role": "assistant", "reasoning_content": "hmm"}}]}),
            json!({"choices": [{"delta": {"content": "Hello"}}]}),
            json!({"choices": [{"delta": {"content": " there"}}]}),
            // a provider that numbers its calls per response: call_0 is already in the history
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_0", "function": {"name": "terminal", "arguments": "{\"command\""}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": ": \"ls\"}"}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 7}}),
        ],
        true,
    ))
    .await;
    let (_d, provider, _route) = local_provider(&base, "chat_completions", true);
    let (r, chunks) = complete(provider.as_ref(), &chat_request(history())).await;
    let r = r.unwrap();
    assert_eq!(r.content.as_deref(), Some("Hello there"));
    assert_eq!(r.reasoning.as_deref(), Some("hmm"));
    assert_eq!(r.model, "m-1-2026");
    assert_eq!(r.finish_reason, FinishReason::ToolCalls);
    assert_eq!(r.tool_calls.len(), 1);
    assert_ne!(r.tool_calls[0].id, "call_0");
    assert_eq!(r.tool_calls[0].arguments, "{\"command\": \"ls\"}");
    assert_eq!(r.usage.unwrap().prompt_tokens(), 30);
    assert_eq!(chunks[0], StreamChunk::ResponseStart);
    assert!(chunks.contains(&StreamChunk::Text("Hello".into())));
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::ToolCallStart { id, .. } if *id == r.tool_calls[0].id))
    );

    let req = seen.lock().unwrap()[0].clone();
    assert_eq!(req.path(), "/v1/chat/completions");
    assert_eq!(req.header("authorization").as_deref(), Some("Bearer sk-local"));
    assert_eq!(req.body["stream"], true);
    assert_eq!(req.body["stream_options"], json!({"include_usage": true}));
    assert_eq!(req.body["max_tokens"], 100);
    assert_eq!(req.body["temperature"], 0.2);
    assert_eq!(req.body["tools"][0]["function"]["name"], "terminal");
    let messages = req.body["messages"].as_array().unwrap();
    assert_eq!(messages[0], json!({"role": "system", "content": "sys"}));
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_0");
    assert_eq!(
        messages[3],
        json!({"role": "tool", "content": "a.txt", "tool_call_id": "call_0", "name": "terminal"})
    );
}

#[tokio::test]
async fn anthropic_streams_end_to_end() {
    let events = [
        json!({"type": "message_start", "message": {"model": "claude-x", "usage": {"input_tokens": 12, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Done"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ];
    let mut script = sse_script(&[], false);
    script.pieces = events
        .iter()
        .map(|e| (5, format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())))
        .collect();
    let (base, seen) = serve(script).await;
    let (_d, provider, route) = local_provider(&base, "anthropic_messages", true);
    assert_eq!(route.api_mode, "anthropic_messages");
    let (r, _) = complete(provider.as_ref(), &chat_request(history())).await;
    let r = r.unwrap();
    assert_eq!(r.content.as_deref(), Some("Done"));
    assert_eq!(r.reasoning.as_deref(), Some("plan"));
    let u = r.usage.unwrap();
    assert_eq!((u.input_tokens, u.cache_read_tokens, u.cache_write_tokens, u.output_tokens), (12, 100, 5, 3));
    assert_eq!(r.provider_data.as_ref().unwrap()[anthropic::REPLAY_KEY][0]["signature"], "sig");

    // The signed thinking goes back verbatim on the next request.
    let mut next = history();
    next.push(r.to_assistant_message());
    next.push(Message::user("more"));
    let _ = complete(provider.as_ref(), &chat_request(next)).await;
    let captured = seen.lock().unwrap().clone();
    let first = &captured[0];
    assert_eq!(first.path(), "/v1/messages");
    assert_eq!(first.header("x-api-key").as_deref(), Some("sk-local"));
    assert_eq!(first.header("anthropic-version").as_deref(), Some("2023-06-01"));
    assert_eq!(first.body["system"][0]["text"], "sys");
    assert_eq!(first.body["messages"][1]["content"][0]["type"], "tool_use");
    let second = &captured[1];
    let replayed =
        second.body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(replayed["content"][0], json!({"type": "thinking", "thinking": "plan", "signature": "sig"}));
}

#[tokio::test]
async fn http_errors_are_classified() {
    let script = |status: &str, extra: &str, body: &str| Script {
        head: format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        pieces: vec![],
        stall: false,
    };
    let (base, _) = serve(script(
        "429 Too Many Requests",
        "Retry-After: 7\r\n",
        r#"{"error": {"message": "slow down", "type": "rate_limit"}}"#,
    ))
    .await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    match complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err() {
        ProviderError::Http { status, retryable, retry_after, message } => {
            assert_eq!(
                (status, retryable, retry_after, message.as_str()),
                (429, true, Some(7.0), "slow down")
            );
        }
        other => panic!("{other:?}"),
    }
    let (base, _) = serve(script(
        "400 Bad Request",
        "",
        r#"{"error": {"message": "This model's maximum context length is 8192 tokens", "type": "invalid_request_error"}}"#,
    ))
    .await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    assert!(matches!(
        complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err(),
        ProviderError::ContextTooLong(_)
    ));
    let (base, _) = serve(script("401 Unauthorized", "", r#"{"error": {"message": "bad key"}}"#)).await;
    let (_d, provider, _) = local_provider(&base, "anthropic_messages", false);
    assert!(matches!(
        complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err(),
        ProviderError::Http { status: 401, retryable: false, .. }
    ));
}

#[tokio::test]
async fn a_whole_json_answer_is_accepted() {
    let body =
        json!({"model": "m-1", "choices": [{"finish_reason": "stop", "message": {"content": "whole"}}]})
            .to_string();
    let (base, _) = serve(Script {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
        pieces: vec![],
        stall: false,
    })
    .await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let (r, chunks) = complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await;
    assert_eq!(r.unwrap().content.as_deref(), Some("whole"));
    assert!(chunks.contains(&StreamChunk::Text("whole".into())));
}

#[tokio::test]
async fn silence_times_out_and_a_cut_stream_is_a_connection_error() {
    let mut stalled = sse_script(&[json!({"choices": [{"delta": {"content": "start"}}]})], false);
    stalled.stall = true;
    let (base, _) = serve(stalled).await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let mut request = chat_request(vec![Message::user("hi")]);
    request.params.timeout_secs = 0.3;
    let started = Instant::now();
    let err = complete(provider.as_ref(), &request).await.0.unwrap_err();
    assert!(matches!(&err, ProviderError::Connection(m) if m.contains("no data")), "{err:?}");
    assert!(err.is_retryable());
    assert!(started.elapsed() < Duration::from_secs(3));

    let (base, _) = serve(sse_script(&[json!({"choices": [{"delta": {"content": "half"}}]})], false)).await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let err = complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await.0.unwrap_err();
    assert!(matches!(err, ProviderError::Connection(_)), "{err:?}");
}

#[tokio::test]
async fn a_cancel_mid_stream_returns_at_once() {
    let mut stalled = sse_script(&[json!({"choices": [{"delta": {"content": "start"}}]})], false);
    stalled.stall = true;
    let (base, _) = serve(stalled).await;
    let (_d, provider, _) = local_provider(&base, "chat_completions", false);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err =
        provider.complete(&chat_request(vec![Message::user("hi")]), &|_| {}, &cancel).await.unwrap_err();
    assert_eq!(err, ProviderError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_missing_key_fails_at_build_time() {
    let (_d, paths, config) = home(
        "",
        "providers:\n  local:\n    base_url: http://127.0.0.1:9/v1\n    api_key_env: NOT_SET_ANYWHERE_KEY\n",
    );
    let route = Route {
        provider: "local".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1:9/v1".into(),
        api_mode: "chat_completions".into(),
    };
    let err = build_provider(&paths, &config, &route).err().unwrap().to_string();
    assert!(err.contains("NOT_SET_ANYWHERE_KEY"), "{err}");
    let mut bad = route.clone();
    bad.api_mode = "bedrock_converse".into();
    let (_d, paths, config) = home("", "providers:\n  local:\n    base_url: http://127.0.0.1:9/v1\n");
    assert!(build_provider(&paths, &config, &bad).is_err());
}

/// Live check of TLS, proxy and CA handling against a public catalog (no key needed).
/// Run with `cargo test -p clite-providers -- --ignored live_`.
#[tokio::test]
#[ignore]
async fn live_openrouter_catalog() {
    let (_d, paths, config) = home("", "");
    let models = refresh_models(&paths, &config, "openrouter").await.unwrap();
    assert!(models.len() > 10);
    assert_eq!(list_models(&paths, &config, "openrouter"), models);
}

// ── Responses API ───────────────────────────────────────────────────────────────────────

#[test]
fn codex_models_speak_the_responses_api() {
    let (_d, paths, config) = home("OPENAI_API_KEY=fake-test-key-not-real\n", "");
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-5-codex")).unwrap();
    assert_eq!(route.api_mode, API_MODE_RESPONSES);
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-5-codex-mini")).unwrap();
    assert_eq!(route.api_mode, API_MODE_RESPONSES);
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-5.5")).unwrap();
    assert_eq!(route.api_mode, API_MODE_CHAT_COMPLETIONS);
    // config can choose the protocol for any model
    let (_d, paths, config) = home(
        "OPENAI_API_KEY=fake-test-key-not-real\n",
        "model:\n  provider: openai\n  default: gpt-5.5\n  api_mode: responses\n",
    );
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().api_mode, API_MODE_RESPONSES);
}

#[tokio::test]
async fn responses_streams_end_to_end_and_replays_its_output() {
    let events = vec![
        json!({"type": "response.created", "response": {"id": "resp_1", "model": "m-1-2026", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "think"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
               "summary": [{"type": "summary_text", "text": "think"}], "encrypted_content": "sealed"}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "id": "fc_1",
               "call_id": "call_r1", "name": "terminal", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{\"command\": \"ls\"}"}),
        json!({"type": "response.function_call_arguments.done", "output_index": 1, "arguments": "{\"command\": \"ls\"}"}),
        json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
               "usage": {"input_tokens": 40, "output_tokens": 9}}}),
    ];
    let (base, seen) = serve(sse_script(&events, false)).await;
    let (_d, provider, route) = local_provider(&base, "responses", true);
    assert_eq!(route.api_mode, "responses");
    let (r, chunks) = complete(provider.as_ref(), &chat_request(history())).await;
    let r = r.unwrap();
    assert_eq!(r.finish_reason, FinishReason::ToolCalls);
    assert_eq!(r.tool_calls[0].id, "call_r1");
    assert_eq!(r.reasoning.as_deref(), Some("think"));
    assert_eq!(r.model, "m-1-2026");
    assert!(chunks.contains(&StreamChunk::Reasoning("think".into())));
    let captured = seen.lock().unwrap()[0].clone();
    assert_eq!(captured.path(), "/v1/responses");
    assert_eq!(captured.header("authorization").as_deref(), Some("Bearer sk-local"));
    assert_eq!(captured.body["store"], false);
    let input = captured.body["input"].as_array().unwrap();
    assert_eq!(
        input[2],
        json!({"type": "function_call", "call_id": "call_0", "name": "terminal", "arguments": "{}"})
    );
    assert_eq!(input[3], json!({"type": "function_call_output", "call_id": "call_0", "output": "a.txt"}));

    // The next request replays the output items exactly, before the tool result.
    let mut messages = history();
    messages.push(r.to_assistant_message());
    messages.push(Message::tool_result("call_r1", "terminal", "b.txt"));
    let (base2, seen2) = serve(sse_script(
        &[json!({"type": "response.completed", "response": {"status": "completed", "output": [
            {"type": "message", "content": [{"type": "output_text", "text": "Two files."}]}]}})],
        false,
    ))
    .await;
    let (_d2, provider2, _route) = local_provider(&base2, "responses", true);
    let (r2, _) = complete(provider2.as_ref(), &chat_request(messages)).await;
    assert_eq!(r2.unwrap().content.as_deref(), Some("Two files."));
    let body = seen2.lock().unwrap()[0].body.clone();
    let input = body["input"].as_array().unwrap();
    let n = input.len();
    assert_eq!(input[n - 3]["encrypted_content"], "sealed");
    assert_eq!(input[n - 2]["call_id"], "call_r1");
    assert_eq!(
        input[n - 1],
        json!({"type": "function_call_output", "call_id": "call_r1", "output": "b.txt"})
    );
}
