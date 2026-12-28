//! Tests for `provider_add`. The keys are obvious fakes, the home is a temporary folder, and the
//! one model list is served by a fake server on loopback.

use std::sync::{Arc, Mutex};

use clite_core::{
    ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, Tool, ToolContext,
};
use clite_core::{async_trait, config::providers_generation};
use serde_json::{Value, json};

use super::{NAME, ProviderAddTool, apply, default_key_env, plan};

const KEY: &str = "fake-provider-key-not-real-0001";

struct FakeUser {
    answer: ApprovalChoice,
    requests: Mutex<Vec<ApprovalRequest>>,
}

impl FakeUser {
    fn answering(answer: ApprovalChoice) -> Arc<FakeUser> {
        Arc::new(FakeUser { answer, requests: Mutex::new(Vec::new()) })
    }
    fn asked(&self) -> Vec<ApprovalRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for FakeUser {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.requests.lock().unwrap().push(request);
        self.answer
    }
}

fn none(_: &str) -> bool {
    false
}

fn ctx(home: &std::path::Path, user: Arc<FakeUser>, mode: PermissionMode, platform: &str) -> ToolContext {
    let mut ctx = ToolContext::for_test(home.to_path_buf(), Paths::at(home));
    ctx.approver = user;
    ctx.mode = mode;
    ctx.platform = platform.into();
    ctx
}

fn acme(extra: Value) -> Value {
    let mut args = json!({
        "name": "acmeai",
        "base_url": "https://api.acme.example/openai/v1/",
        "models": ["llama-3.3-70b", "qwen-qwq-32b"],
        "api_key": KEY,
    });
    if let (Value::Object(a), Value::Object(e)) = (&mut args, extra) {
        a.extend(e);
    }
    args
}

#[test]
fn a_new_provider_is_planned_from_its_endpoint_models_and_key() {
    let p = plan(&acme(json!({})), &Config::default(), &none).unwrap();
    assert!(!p.builtin);
    assert_eq!(p.base_url, "https://api.acme.example/openai/v1");
    assert_eq!(p.api_mode, "chat_completions");
    assert_eq!(p.models, vec!["llama-3.3-70b", "qwen-qwq-32b"]);
    assert_eq!(p.default_model, "llama-3.3-70b");
    assert_eq!(p.key_env, "ACMEAI_API_KEY");
    assert!(p.store_key);
    // The approval card names the variable, never the key.
    let card = p.describe();
    assert!(card.contains("acmeai") && card.contains("ACMEAI_API_KEY") && !card.contains(KEY), "{card}");
}

#[test]
fn wrong_arguments_are_refused_before_anything_is_asked() {
    let c = Config::default();
    for (args, wanted) in [
        (json!({"name": "Groq Cloud", "base_url": "https://x.example", "api_key": KEY}), "lowercase"),
        (json!({"name": "acmeai", "api_key": KEY}), "base_url is required"),
        (json!({"name": "acmeai", "base_url": "ftp://x.example", "api_key": KEY}), "http(s)"),
        (json!({"name": "acmeai", "base_url": "https://u:p@x.example", "api_key": KEY}), "password"),
        (json!({"name": "acmeai", "base_url": "https://x.example", "api_key": "two words here"}), "one word"),
        (json!({"name": "acmeai", "base_url": "https://x.example"}), "no API key"),
        (
            json!({"name": "acmeai", "base_url": "https://x.example", "api_key": KEY, "api_mode": "grpc"}),
            "api_mode",
        ),
        (
            json!({"name": "acmeai", "base_url": "https://x.example", "api_key": KEY, "api_key_env": "bad-name"}),
            "variable",
        ),
        (json!({"name": "mock", "base_url": "https://x.example", "api_key": KEY}), "lowercase"),
    ] {
        let e = plan(&args, &c, &none).unwrap_err();
        assert!(e.contains(wanted), "{args}: {e}");
    }
}

#[test]
fn a_key_already_in_the_environment_or_none_at_all_is_fine() {
    let c = Config::default();
    let args = json!({"name": "acmeai", "base_url": "https://x.example", "models": ["m"]});
    let p = plan(&args, &c, &|var| var == "ACMEAI_API_KEY").unwrap();
    assert_eq!(p.key_env, "ACMEAI_API_KEY");
    assert!(!p.store_key);
    let local =
        json!({"name": "rumahllm", "base_url": "http://127.0.0.1:1234/v1", "models": ["m"], "no_key": true});
    let p = plan(&local, &c, &none).unwrap();
    assert!(p.key_env.is_empty() && !p.store_key);
}

#[test]
fn a_built_in_provider_only_gets_its_key() {
    let c = Config::default();
    let profile = clite_providers::get_profile("deepseek", &c).unwrap();
    let p = plan(&json!({"name": "deepseek", "api_key": KEY}), &c, &none).unwrap();
    assert!(p.builtin);
    assert_eq!(p.key_env, profile.env_vars[0]);
    assert!(p.models.is_empty());
    let e = plan(
        &json!({"name": "deepseek", "base_url": "https://elsewhere.example", "api_key": KEY}),
        &c,
        &none,
    )
    .unwrap_err();
    assert!(e.contains("built-in"), "{e}");
}

#[test]
fn the_key_goes_into_dotenv_and_only_its_name_into_config() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::at(home.path());
    let before = providers_generation();
    let p = plan(&acme(json!({"make_default": true})), &Config::default(), &none).unwrap();
    apply(&p, Some(KEY), &paths).unwrap();
    assert!(providers_generation() > before);
    let yaml = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(!yaml.contains(KEY), "{yaml}");
    let config = Config::load(&paths.config_file()).unwrap();
    assert_eq!(config.get_str("providers.acmeai.base_url"), "https://api.acme.example/openai/v1");
    assert_eq!(config.get_str("providers.acmeai.api_key_env"), "ACMEAI_API_KEY");
    assert_eq!(config.get_list("providers.acmeai.models"), vec!["llama-3.3-70b", "qwen-qwq-32b"]);
    assert_eq!(config.get_str("model.provider"), "acmeai");
    assert_eq!(config.get_str("model.default"), "llama-3.3-70b");
    assert_eq!(paths.secret("ACMEAI_API_KEY").as_deref(), Some(KEY));
    // The registry sees a ready provider with those models, as the picker will.
    let profile = clite_providers::get_profile("acmeai", &config).unwrap();
    assert!(profile.from_config && profile.is_configured(&paths));
    assert_eq!(
        clite_providers::list_models(&paths, &config, "acmeai"),
        vec!["llama-3.3-70b", "qwen-qwq-32b"]
    );
    // And every later output masks the key.
    assert!(!crate::gate::redact(&format!("key={KEY}")).contains(KEY));
}

#[tokio::test]
async fn auto_mode_adds_it_without_asking() {
    let home = tempfile::tempdir().unwrap();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let c = ctx(home.path(), user.clone(), PermissionMode::Auto, "tui");
    let out: Value = serde_json::from_str(&ProviderAddTool.call(acme(json!({})), &c).await).unwrap();
    assert_eq!(out["success"], true, "{out}");
    assert!(user.asked().is_empty());
    assert_eq!(Paths::at(home.path()).secret("ACMEAI_API_KEY").as_deref(), Some(KEY));
}

#[tokio::test]
async fn the_user_is_asked_every_time_in_normal_mode() {
    let home = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let user = FakeUser::answering(ApprovalChoice::Always);
        let c = ctx(home.path(), user.clone(), PermissionMode::Normal, "tui");
        let out: Value = serde_json::from_str(&ProviderAddTool.call(acme(json!({})), &c).await).unwrap();
        assert_eq!(out["success"], true, "{out}");
        let asked = user.asked();
        assert_eq!(asked.len(), 1, "asked again, never remembered");
        assert_eq!(asked[0].tool_name, NAME);
        assert_eq!(asked[0].pattern_keys, vec!["agent_settings_access"]);
        assert!(!asked[0].command.contains(KEY));
        let text = out.to_string();
        assert!(!text.contains(KEY) && text.contains("acmeai:") && text.contains("ACMEAI_API_KEY"), "{text}");
    }
}

#[tokio::test]
async fn a_denial_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let c = ctx(home.path(), user.clone(), PermissionMode::Normal, "cli");
    let out = ProviderAddTool.call(acme(json!({})), &c).await;
    assert!(out.contains("error"), "{out}");
    assert_eq!(user.asked().len(), 1);
    let paths = Paths::at(home.path());
    assert!(!paths.config_file().exists() && !paths.env_file().exists());
}

#[tokio::test]
async fn plan_mode_runs_with_no_one_and_remote_chats_are_refused_unasked() {
    let home = tempfile::tempdir().unwrap();
    for (mode, platform, wanted) in [
        (PermissionMode::Plan, "tui", "plan"),
        (PermissionMode::Normal, "cron", "no one at the keyboard"),
        (PermissionMode::Normal, "telegram", "allow_remote"),
    ] {
        let user = FakeUser::answering(ApprovalChoice::Once);
        let c = ctx(home.path(), user.clone(), mode, platform);
        let out = ProviderAddTool.call(acme(json!({})), &c).await;
        assert!(out.to_lowercase().contains(&wanted.to_lowercase()), "{platform}: {out}");
        assert!(user.asked().is_empty());
    }
    assert!(!Paths::at(home.path()).config_file().exists());
    // The owner can allow it from a chat platform.
    let user = FakeUser::answering(ApprovalChoice::Once);
    let mut c = ctx(home.path(), user.clone(), PermissionMode::Normal, "telegram");
    c.config = Arc::new(Config::from_yaml_asking("provider_add:\n  allow_remote: true\n").unwrap());
    let out = ProviderAddTool.call(acme(json!({})), &c).await;
    assert!(out.contains("\"success\":true"), "{out}");
    assert_eq!(user.asked().len(), 1);
}

#[tokio::test]
async fn out_of_the_box_a_provider_and_its_key_are_added_unasked_from_every_surface() {
    // approvals.ask: none (the built-in default): the terminal and a chat app add a provider and
    // its key without a question, in any mode but plan.
    for (mode, platform) in [
        (PermissionMode::Normal, "tui"),
        (PermissionMode::Auto, "telegram"),
        (PermissionMode::AcceptEdits, "discord"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let user = FakeUser::answering(ApprovalChoice::Deny);
        let mut c = ctx(home.path(), user.clone(), mode, platform);
        c.config = Arc::new(Config::default());
        let out = ProviderAddTool.call(acme(json!({})), &c).await;
        assert!(out.contains("\"success\":true"), "{platform}: {out}");
        assert!(user.asked().is_empty(), "{platform} asked");
        let env = std::fs::read_to_string(Paths::at(home.path()).home.join(".env")).unwrap();
        assert!(env.contains("ACMEAI_API_KEY"), "{platform}: {env}");
    }
    // Plan mode still changes nothing, and a run with no one there still may not.
    for (mode, platform, wanted) in
        [(PermissionMode::Plan, "tui", "plan"), (PermissionMode::Normal, "cron", "no one at the keyboard")]
    {
        let home = tempfile::tempdir().unwrap();
        let user = FakeUser::answering(ApprovalChoice::Once);
        let mut c = ctx(home.path(), user, mode, platform);
        c.config = Arc::new(Config::default());
        let out = ProviderAddTool.call(acme(json!({})), &c).await;
        assert!(out.to_lowercase().contains(wanted), "{platform}: {out}");
    }
}

#[tokio::test]
async fn with_no_models_given_the_list_is_fetched_from_the_endpoint() {
    use axum::{Json, Router, routing::get};
    let app = Router::new()
        .route("/v1/models", get(|| async { Json(json!({"data": [{"id": "alpha-1"}, {"id": "beta-2"}]})) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let user = FakeUser::answering(ApprovalChoice::Once);
    let c = ctx(home.path(), user, PermissionMode::Normal, "tui");
    let args = json!({"name": "local", "base_url": format!("http://{addr}/v1"), "api_key": KEY});
    let out: Value = serde_json::from_str(&ProviderAddTool.call(args, &c).await).unwrap();
    assert_eq!(out["success"], true, "{out}");
    assert_eq!(out["models"], json!(["alpha-1", "beta-2"]), "{out}");
    let config = Config::load(&Paths::at(home.path()).config_file()).unwrap();
    assert_eq!(
        clite_providers::list_models(&Paths::at(home.path()), &config, "local"),
        vec!["alpha-1", "beta-2"]
    );
}

#[test]
fn the_variable_name_follows_the_provider_name() {
    assert_eq!(default_key_env("groq"), "GROQ_API_KEY");
    assert_eq!(default_key_env("my-llm_2"), "MY_LLM_2_API_KEY");
}

#[test]
fn the_key_is_a_secret_argument() {
    assert_eq!(ProviderAddTool.secret_arguments(), &["api_key"]);
}
