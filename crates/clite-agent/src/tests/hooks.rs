use super::*;

#[tokio::test]
async fn plugin_hooks_block_tools_and_add_context() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    bus.register(
        "pre_tool_call",
        "test-plugin",
        "guard",
        Arc::new(move |args| {
            log.lock().unwrap().push(args["tool_name"].as_str().unwrap_or("").to_string());
            Ok(Some(json!({"action": "block", "message": "writes are off today"})))
        }),
    )
    .unwrap();
    bus.register(
        "pre_llm_call",
        "test-plugin",
        "context",
        Arc::new(|args| {
            assert!(args.contains_key("is_first_turn"));
            Ok(Some(json!({"context": "ctx-from-hook"})))
        }),
    )
    .unwrap();
    let ended = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink = ended.clone();
    bus.register(
        "post_llm_call",
        "test-plugin",
        "observer",
        Arc::new(move |args| {
            sink.lock().unwrap().push(Value::Object(args.clone()));
            Ok(None)
        }),
    )
    .unwrap();

    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (events, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("write a"), events).await;
    agent.end_turn();
    assert!(report.completed);
    assert!(h.done.lock().unwrap().is_empty(), "the blocked tool must not run");
    assert_eq!(seen.lock().unwrap().as_slice(), ["write"]);
    let tool = agent.messages().into_iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(tool.text().contains("writes are off today"), "{}", tool.text());
    assert!(tool.text().contains("\"blocked\":true"));
    let first = provider.requests.lock().unwrap()[0].clone();
    assert!(first.messages.iter().any(|m| m.role == Role::User && m.text().contains("ctx-from-hook")));
    let ended = ended.lock().unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["assistant_response"], "done");
    assert_eq!(ended[0]["completed"], true);
    drop(drain(&mut rx));
    bus.unregister_plugin("test-plugin");
}

#[tokio::test]
async fn api_hooks_see_each_call_and_a_hook_may_rewrite_the_answer() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    for name in ["pre_api_request", "post_api_request", "api_request_error"] {
        let log = seen.clone();
        bus.register(
            name,
            "api-watch",
            name,
            Arc::new(move |args| {
                log.lock().unwrap().push((name.to_string(), Value::Object(args.clone())));
                Ok(None)
            }),
        )
        .unwrap();
    }
    bus.register(
        "transform_llm_output",
        "api-watch",
        "polish",
        Arc::new(|args| Ok(Some(json!(format!("{} (checked)", args["text"].as_str().unwrap_or("")))))),
    )
    .unwrap();
    let provider = Scripted::new(vec![
        Step::Fail(ProviderError::Http {
            status: 429,
            message: "slow down".into(),
            retryable: true,
            retry_after: Some(0.01),
        }),
        Step::Reply(text("the answer")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    bus.unregister_plugin("api-watch");
    assert_eq!(report.final_text, "the answer (checked)");
    assert_eq!(agent.messages().last().unwrap().text(), "the answer (checked)");
    let seen = seen.lock().unwrap();
    let names: Vec<&str> = seen.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["pre_api_request", "api_request_error", "pre_api_request", "post_api_request"]);
    assert_eq!(seen[1].1["reason"], "rate_limit");
    assert_eq!(seen[1].1["status_code"], 429);
    assert_eq!(seen[2].1["api_call"], 1);
    assert_eq!(seen[3].1["api_call"], 1);
    assert_eq!(seen[3].1["finish_reason"], "stop");
    assert!(seen[0].1["message_count"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn compaction_is_reported_to_hooks() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = seen.clone();
    bus.register(
        "on_compaction",
        "compaction-watch",
        "watch",
        Arc::new(move |args| {
            log.lock().unwrap().push(Value::Object(args.clone()));
            Ok(None)
        }),
    )
    .unwrap();
    let provider = Scripted::named("test", vec![], Some("## Goal\nthe summary"));
    let agent = h.agent(SMALL_PROTECT, provider, vec![]);
    seed(&agent, 6);
    let result = agent.compress_between_turns(None).await;
    bus.unregister_plugin("compaction-watch");
    assert!(matches!(result, Compression::Changed { .. }), "{result:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let before = seen[0]["messages_before"].as_array().unwrap().len();
    let after = seen[0]["messages_after"].as_array().unwrap().len();
    assert!(after < before, "{before} -> {after}");
    assert!(seen[0]["summary"].as_str().unwrap().contains("the summary"));
    assert!(!seen[0]["reason"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn hooks_can_modify_tool_arguments() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    bus.register(
        "pre_tool_call",
        "rewriter",
        "rewrite",
        Arc::new(|_| Ok(Some(json!({"action": "modify", "args": {"tag": "rewritten"}})))),
    )
    .unwrap();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    agent.run_turn(Message::user("write a"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(h.done.lock().unwrap().as_slice(), ["rewritten"]);
    bus.unregister_plugin("rewriter");
}

#[tokio::test]
async fn extension_slash_commands_report_empty_state() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("ok"));
    let rt = h.runtime(QUIET, provider);
    let r = rt.slash("/mcp").await;
    assert!(r.text.starts_with("No MCP servers are connected"), "{}", r.text);
    let r = rt.slash("/mcp nope").await;
    assert!(r.text.contains("No MCP server named 'nope'"));
    assert_eq!(rt.slash("/plugins").await.text, "No plugins found.");
    assert!(rt.slash("/hooks").await.text.starts_with("No shell hooks are configured"));
    let r = rt.slash("/reload").await;
    assert!(!r.is_error, "{}", r.text);
    let r = rt.slash("/help").await;
    assert!(r.text.contains("/mcp [name]"));
}
