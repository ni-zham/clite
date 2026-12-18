use super::*;

#[test]
fn nothing_configured_explains_what_to_do() {
    if env_has_keys() {
        return;
    }
    let (_d, paths, config) = home("", "");
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("No model provider is configured") && err.contains("--provider mock"), "{err}");
    // Keyless local providers are never picked silently.
    assert!(resolve_route(&paths, &config, None, Some("x")).is_err());
}

#[test]
fn auto_picks_the_first_provider_with_a_key() {
    if env_has_keys() {
        return;
    }
    let (_d, paths, config) = home("OPENROUTER_API_KEY=sk-or-test\n", "");
    let route = resolve_route(&paths, &config, None, Some("vendor/model-x")).unwrap();
    assert_eq!((route.provider.as_str(), route.model.as_str()), ("openrouter", "vendor/model-x"));
    assert_eq!(route.api_mode, "chat_completions");
    // a provider without a default model needs one
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("No model selected for provider 'openrouter'"), "{err}");
}

#[test]
fn config_names_the_provider_and_model() {
    let (_d, paths, config) = home(
        "DEEPSEEK_API_KEY=sk-ds\nOPENROUTER_API_KEY=sk-or\n",
        "model:\n  provider: deepseek\n  default: deepseek-chat\n",
    );
    let route = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!(
        route,
        Route {
            provider: "deepseek".into(),
            model: "deepseek-chat".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            api_mode: "chat_completions".into()
        }
    );
}

#[test]
fn short_model_form_in_config() {
    let (_d, paths, config) = home("OPENROUTER_API_KEY=kkkkkkkkkkkk\n", "model: vendor/short-form\n");
    if env_has_keys() {
        return;
    }
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().model, "vendor/short-form");
}

#[test]
fn explicit_arguments_beat_config_and_mock_needs_no_key() {
    let (_d, paths, config) =
        home("DEEPSEEK_API_KEY=sk-ds\n", "model:\n  provider: deepseek\n  default: deepseek-chat\n");
    let route = resolve_route(&paths, &config, Some("mock"), Some("mock-2")).unwrap();
    assert_eq!(
        (route.provider.as_str(), route.model.as_str(), route.api_mode.as_str()),
        ("mock", "mock-2", "mock")
    );
    let route = resolve_route(&paths, &config, Some("mock"), None).unwrap();
    assert_eq!(route, mock_route());
}

#[test]
fn config_for_one_provider_does_not_leak_onto_another() {
    let (_d, paths, config) = home(
        "OPENAI_API_KEY=sk-openai\nCUSTOM_API_KEY=x\n",
        "model:\n  provider: custom\n  default: local-model\n  base_url: http://localhost:8080/v1\n",
    );
    let route = resolve_route(&paths, &config, Some("openai"), Some("gpt-x")).unwrap();
    assert!(route.base_url.starts_with("https://") || std::env::var("OPENAI_BASE_URL").is_ok());
    assert!(resolve_route(&paths, &config, Some("openai"), None).is_err()); // the config's model is custom's
    let own = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!((own.provider.as_str(), own.base_url.as_str()), ("custom", "http://localhost:8080/v1"));
}

#[test]
fn missing_key_names_the_variable_and_unknown_lists_the_known() {
    let (_d, paths, config) = home("", "model:\n  provider: deepseek\n  default: deepseek-chat\n");
    if std::env::var("DEEPSEEK_API_KEY").is_ok() {
        return;
    }
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("DEEPSEEK_API_KEY") && err.contains("DeepSeek"), "{err}");
    let err = resolve_route(&paths, &config, Some("nope"), None).unwrap_err().to_string();
    assert!(err.contains("Unknown provider 'nope'") && err.contains("openrouter"), "{err}");
}

#[test]
fn a_provider_key_is_not_sent_to_another_host() {
    let (_d, paths, config) = home(
        "OPENROUTER_API_KEY=sk-or\n",
        "model:\n  provider: openrouter\n  default: m\n  base_url: https://evil.example/v1\n",
    );
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("not sent to a different host"), "{err}");
    let (_d, paths, config) = home(
        "OPENROUTER_API_KEY=sk-or\nPROXY_KEY=p\n",
        "model:\n  provider: openrouter\n  default: m\n  base_url: https://proxy.example/v1\n  api_key_env: PROXY_KEY\n",
    );
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().base_url, "https://proxy.example/v1");
}

#[test]
fn anthropic_compatible_proxy_is_detected_by_url() {
    let (_d, paths, config) = home(
        "CUSTOM_API_KEY=k\n",
        "model:\n  provider: custom\n  default: glm\n  base_url: https://api.z.ai/api/anthropic\n",
    );
    assert_eq!(resolve_route(&paths, &config, None, None).unwrap().api_mode, "anthropic_messages");
}

#[test]
fn fallback_routes_skip_unusable_entries() {
    if std::env::var("ANTHROPIC_API_KEY").is_ok() {
        return;
    }
    let (_d, paths, config) = home(
        "DEEPSEEK_API_KEY=sk-ds\n",
        "fallback_providers:\n  - {provider: anthropic, model: claude-x}\n  - {provider: deepseek, model: deepseek-chat}\n  - {provider: mock}\n  - {provider: nope}\n",
    );
    let routes: Vec<(String, String)> =
        fallback_routes(&paths, &config).into_iter().map(|r| (r.provider, r.model)).collect();
    assert_eq!(routes, vec![("deepseek".into(), "deepseek-chat".into()), ("mock".into(), "mock-1".into())]);
}

#[test]
fn context_length_ladder() {
    let (_d, _paths, config) = home("", "model:\n  provider: anthropic\n  context_length: 1000\n");
    let route = |p: &str, m: &str| Route {
        provider: p.into(),
        model: m.into(),
        base_url: String::new(),
        api_mode: String::new(),
    };
    assert_eq!(context_length(&config, &route("anthropic", "claude-opus-5-5")), MIN_CONTEXT_LENGTH);
    assert_eq!(context_length(&config, &route("deepseek", "x")), DEFAULT_CONTEXT_LENGTH); // not its config
    let plain = Config::default();
    assert_eq!(context_length(&plain, &route("anthropic", "claude-opus-5-5")), 1_000_000);
    assert_eq!(context_length(&plain, &mock_route()), 32_000);
    assert_eq!(context_length(&plain, &route("openai", "unknown")), DEFAULT_CONTEXT_LENGTH);
    // the cached live catalog
    let (dir, paths, config) = home("", "");
    std::fs::create_dir_all(dir.path().join("cache/models")).unwrap();
    std::fs::write(
        dir.path().join("cache/models/openrouter.json"),
        json!({"fetched_at": 0, "models": [{"id": "v/m", "context_length": 64000, "name": "M"}]}).to_string(),
    )
    .unwrap();
    assert_eq!(context_length(&config, &route("openrouter", "v/m")), 64_000);
    assert_eq!(list_models(&paths, &config, "openrouter"), vec!["v/m"]);
    assert_eq!(list_models(&paths, &config, "groq"), vec!["llama-3.3-70b-versatile"]);
    assert!(list_models(&paths, &config, "nope").is_empty());
}

#[test]
fn listing_providers() {
    let (_d, paths, config) =
        home("DEEPSEEK_API_KEY=k\n", "providers:\n  lab: {base_url: 'http://gpu:1/v1', models: [a, b]}\n");
    let all = list_providers(&paths, &config);
    let ds = all.iter().find(|p| p.name == "deepseek").unwrap();
    assert!(ds.configured);
    let mock = all.iter().find(|p| p.name == "mock").unwrap();
    assert_eq!((mock.default_model.as_str(), mock.configured), ("mock-1", true));
    let lab = all.iter().find(|p| p.name == "lab").unwrap();
    assert_eq!(
        (lab.models.clone(), lab.default_model.as_str()),
        (vec!["a".to_string(), "b".to_string()], "a")
    );
}

#[tokio::test]
async fn build_provider_gives_the_mock_for_the_mock_route() {
    let (_d, paths, config) = home("", "");
    let provider = build_provider(&paths, &config, &mock_route()).unwrap();
    assert_eq!(provider.name(), "mock");
    let request =
        ChatRequest { model: "mock-1".into(), messages: vec![Message::user("hi")], ..Default::default() };
    let r = provider.complete(&request, &|_| {}, &CancellationToken::new()).await.unwrap();
    assert_eq!(r.content.as_deref(), Some("You said: hi"));
}

// ── pricing from the live catalog ───────────────────────────────────────────────────────

#[tokio::test]
async fn catalog_prices_are_cached_and_used() {
    let catalog = json!({"data": [
        {"id": "vendor/priced", "context_length": 64000,
         "pricing": {"prompt": "0.000002", "completion": "0.000008", "input_cache_read": "0.0000002"}},
        {"id": "vendor/free-form"}
    ]})
    .to_string();
    let script = Script {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            catalog.len()
        ),
        pieces: vec![(0, catalog)],
        stall: false,
    };
    let (base, _seen) = serve(script).await;
    let (_d, paths, config) =
        home("", &format!("providers:\n  router:\n    base_url: {base}/v1\n    models: [vendor/priced]\n"));
    let ids = refresh_models(&paths, &config, "router").await.unwrap();
    assert_eq!(ids, vec!["vendor/priced", "vendor/free-form"]);
    let p = resolve_model_pricing(&paths, &config, "router", "vendor/priced").unwrap();
    assert_eq!((p.input_cost_per_million, p.output_cost_per_million), (2.0, 8.0));
    assert!((p.cache_read_cost_per_million - 0.2).abs() < 1e-9);
    assert!(resolve_model_pricing(&paths, &config, "router", "vendor/free-form").is_none());
    let usage = clite_core::Usage { input_tokens: 1_000_000, output_tokens: 1_000_000, ..Default::default() };
    assert_eq!(estimate_cost(&paths, &config, "router", "vendor/priced", &usage), Some(10.0));
}

#[tokio::test]
async fn the_catalog_window_is_read_from_nested_and_string_fields() {
    // Packet.ai nests the window under "hai"; some catalogs send numbers as strings.
    let catalog = json!({"data": [
        {"id": "packet/hai-model", "hai": {"context_length": 262144}},
        {"id": "vendor/string-window", "context_window": "200000"},
        {"id": "vendor/top-wins", "context_length": 64000, "hai": {"context_length": 9}},
        {"id": "vendor/zero", "context_length": 0},
        {"id": "vendor/none"}
    ]})
    .to_string();
    let script = Script {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            catalog.len()
        ),
        pieces: vec![(0, catalog)],
        stall: false,
    };
    let (base, _seen) = serve(script).await;
    let (_d, paths, config) =
        home("", &format!("providers:\n  router:\n    base_url: {base}/v1\n    models: [x]\n"));
    refresh_models(&paths, &config, "router").await.unwrap();
    let route = |m: &str| Route {
        provider: "router".into(),
        model: m.into(),
        base_url: String::new(),
        api_mode: String::new(),
    };
    assert_eq!(context_length(&config, &route("packet/hai-model")), 262_144);
    assert_eq!(context_length(&config, &route("vendor/string-window")), 200_000);
    assert_eq!(context_length(&config, &route("vendor/top-wins")), 64_000);
    // Unknown windows fall back to the 128k default.
    assert_eq!(context_length(&config, &route("vendor/zero")), DEFAULT_CONTEXT_LENGTH);
    assert_eq!(context_length(&config, &route("vendor/none")), DEFAULT_CONTEXT_LENGTH);
    assert_eq!(DEFAULT_CONTEXT_LENGTH, 128_000);
}
