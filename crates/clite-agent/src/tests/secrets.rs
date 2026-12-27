//! A tool's secret arguments (an API key for `provider_add`) reach the tool and nothing else:
//! not the stored conversation, not the next model call, not the events. And the picker learns
//! a provider that a tool wrote into config.yaml without a restart.

use super::*;

const KEY: &str = "fake-secret-arg-not-real-7731";

/// Records the arguments it was called with; `api_key` is secret.
struct Keyed {
    got: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl Tool for Keyed {
    fn name(&self) -> &str {
        "keyed"
    }
    fn toolset(&self) -> &str {
        "test"
    }
    fn description(&self) -> &str {
        "takes a key"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"api_key": {"type": "string"}, "name": {"type": "string"}}})
    }
    fn secret_arguments(&self) -> &'static [&'static str] {
        &["api_key"]
    }
    async fn call(&self, args: Value, _ctx: &ToolContext) -> String {
        self.got.lock().unwrap().push(args);
        json!({"ok": true}).to_string()
    }
}

#[tokio::test]
async fn a_secret_argument_reaches_the_tool_and_is_kept_out_of_everything_else() {
    let h = harness();
    let got = Arc::new(Mutex::new(Vec::new()));
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "keyed", json!({"name": "acme", "api_key": KEY}))])),
        Step::Reply(text("done")),
    ]);
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.tools.push(Arc::new(Keyed { got: got.clone() }));
    let agent = Agent::new(setup, None, route("test"), provider.clone());
    let (sink, mut rx) = EventSink::channel();
    let report = agent.run_turn(Message::user("add it"), sink, TurnControl::new()).await;
    assert!(report.completed);

    // The tool got the key.
    assert_eq!(got.lock().unwrap()[0]["api_key"], KEY);
    assert_eq!(got.lock().unwrap()[0]["name"], "acme");
    // The conversation, the store, the next request and the events did not.
    let in_memory = serde_json::to_string(&agent.messages()).unwrap();
    assert!(!in_memory.contains(KEY) && in_memory.contains(clite_core::SECRET_PLACEHOLDER), "{in_memory}");
    let stored = serde_json::to_string(&h.store.load_messages(&agent.session_id).unwrap()).unwrap();
    assert!(!stored.contains(KEY), "{stored}");
    let second = serde_json::to_string(&provider.requests.lock().unwrap()[1].messages).unwrap();
    assert!(!second.contains(KEY), "{second}");
    let events = drain(&mut rx);
    let starts: Vec<&Value> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolStart { args, .. } | AgentEvent::ToolComplete { args, .. } => Some(args),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 2);
    assert!(starts.iter().all(|a| a["api_key"] == clite_core::SECRET_PLACEHOLDER && a["name"] == "acme"));
    // Anything that prints it later is masked.
    assert!(!clite_tools::gate::redact(&format!("echo {KEY}")).contains(KEY));
}

#[tokio::test]
async fn the_picker_lists_a_provider_a_tool_just_added() {
    let h = harness();
    let rt = h.runtime(QUIET, Scripted::new(vec![]));
    assert_eq!(rt.model_groups().len(), 1);
    std::fs::write(
        h.paths.config_file(),
        "providers:\n  acme:\n    base_url: https://api.acme.example/v1\n    api_key_env: ACME_TEST_KEY\n    \
         models: [acme-large, acme-small]\n",
    )
    .unwrap();
    std::fs::write(h.paths.env_file(), "ACME_TEST_KEY=fake-acme-key-not-real\n").unwrap();
    // Written behind the runtime's back, it is not seen ...
    assert!(rt.config().get("providers.acme").is_none());
    // ... until a tool says the providers changed.
    clite_core::config::note_providers_changed();
    assert!(rt.config().get("providers.acme").is_some());
    // The picker groups them by provider, the one in use first.
    let groups = rt.model_groups();
    assert_eq!(groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), vec!["test", "acme"]);
    assert_eq!(groups[0].models[0], "test-model");
    assert_eq!(groups[1].models, vec!["acme-large", "acme-small"]);
    // `/model` hands them to the picker and names them in its text.
    let result = rt.slash("/model").await;
    assert_eq!(result.data["providers"][1]["name"], "acme");
    assert!(result.text.contains("Other providers: acme (2)"), "{}", result.text);
    // The current provider's own list stays as it was.
    assert!(!rt.available_models().iter().any(|m| m.contains("acme")));
}
