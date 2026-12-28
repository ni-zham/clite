//! Provider profiles: everything about one inference provider, declared in one place.
//!
//! Mirrors `clite/providers/base.py`, `registry.py` and the bundled `model-providers` plugins.

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};

use clite_core::{Config, Paths};

use crate::oauth::{OAuthConfig, OAuthStyle};
use crate::pricing::ModelPricing;

pub const API_MODE_CHAT_COMPLETIONS: &str = "chat_completions";
pub const API_MODE_ANTHROPIC: &str = "anthropic_messages";
pub const API_MODE_RESPONSES: &str = "responses";
pub const API_MODE_MOCK: &str = "mock";

/// Provider behaviour that differs from a plain OpenAI-compatible endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirks {
    Plain,
    OpenAI,
    OpenRouter,
    Anthropic,
    Moonshot,
    Azure,
}

/// How a request is authenticated when it is not a plain key header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signing {
    /// The key (or OAuth token) goes in `auth_header`.
    None,
    /// AWS SigV4 per request (Bedrock); the route's key is the credential JSON.
    AwsSigV4,
    /// A Google service account's JWT traded for an access token (Vertex); the route's key is
    /// the service-account JSON.
    GoogleServiceAccount,
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub aliases: Vec<String>,
    pub display_name: String,
    pub description: String,
    pub signup_url: String,
    pub api_mode: String,
    /// API key variables, highest priority first.
    pub env_vars: Vec<String>,
    pub base_url: String,
    /// Variable that overrides `base_url` (self-hosted, proxies).
    pub base_url_env: String,
    pub models_url: String,
    /// No credential at all (local servers, the mock).
    pub auth_none: bool,
    pub auth_header: String,
    pub auth_scheme: String,
    pub supports_model_listing: bool,
    /// Picked by auto resolution; false for local/offline providers and config endpoints.
    pub auto_select: bool,
    /// A router in front of many vendors (`vendor/model` ids): pickers ask for the vendor first.
    pub grouped_models: bool,
    pub fallback_models: Vec<String>,
    pub default_model: String,
    /// Exact id or id prefix -> tokens (longest prefix wins).
    pub context_lengths: Vec<(String, u64)>,
    /// Exact id or id prefix -> rates (longest prefix wins).
    pub model_pricing: Vec<(String, ModelPricing)>,
    pub default_headers: Vec<(String, String)>,
    pub default_max_tokens: Option<u64>,
    pub max_tokens_param: String,
    pub quirks: Quirks,
    /// OAuth login (`clite-rust auth login NAME`), when the provider offers one.
    pub oauth: Option<OAuthConfig>,
    /// Request signing that replaces the key header (Bedrock, Vertex).
    pub signing: Signing,
    /// Embedding models served on the OpenAI-style `/embeddings` route (empty: none known; a
    /// user can still name one in `embeddings.model`).
    pub embedding_models: Vec<String>,
    pub default_embedding_model: String,
    /// The body field that asks for a vector size; empty when the API cannot resize.
    pub embedding_dimensions_param: String,
    /// Inputs per request (some APIs cap it low).
    pub embedding_batch_size: usize,
    /// Model id prefix -> text put before a search query (instruction-tuned embedders).
    pub embedding_query_prefixes: Vec<(String, String)>,
    /// Defined under `providers:` in config.yaml.
    pub from_config: bool,
}

impl Profile {
    /// A profile that only carries an OAuth login, for a service that is no model provider
    /// (Google Drive for `clite-rust backup`). Its tokens live in `auth.json` under `name`.
    pub fn oauth_only(name: &str, display: &str, oauth: OAuthConfig) -> Self {
        let mut profile = Profile::new(name, display, "");
        profile.auto_select = false;
        profile.supports_model_listing = false;
        profile.oauth = Some(oauth);
        profile
    }

    fn new(name: &str, display: &str, description: &str) -> Self {
        Profile {
            name: name.to_string(),
            aliases: Vec::new(),
            display_name: display.to_string(),
            description: description.to_string(),
            signup_url: String::new(),
            api_mode: API_MODE_CHAT_COMPLETIONS.to_string(),
            env_vars: Vec::new(),
            base_url: String::new(),
            base_url_env: String::new(),
            models_url: String::new(),
            auth_none: false,
            auth_header: "Authorization".to_string(),
            auth_scheme: "Bearer".to_string(),
            supports_model_listing: true,
            auto_select: true,
            grouped_models: false,
            fallback_models: Vec::new(),
            default_model: String::new(),
            context_lengths: Vec::new(),
            model_pricing: Vec::new(),
            default_headers: Vec::new(),
            default_max_tokens: None,
            max_tokens_param: "max_tokens".to_string(),
            quirks: Quirks::Plain,
            oauth: None,
            signing: Signing::None,
            embedding_models: Vec::new(),
            default_embedding_model: String::new(),
            embedding_dimensions_param: "dimensions".to_string(),
            embedding_batch_size: 64,
            embedding_query_prefixes: Vec::new(),
            from_config: false,
        }
    }
    fn env(mut self, vars: &[&str]) -> Self {
        self.env_vars = vars.iter().map(|s| s.to_string()).collect();
        self
    }
    fn url(mut self, base: &str, env: &str) -> Self {
        self.base_url = base.to_string();
        self.base_url_env = env.to_string();
        self
    }
    fn models(mut self, models: &[&str]) -> Self {
        self.fallback_models = models.iter().map(|s| s.to_string()).collect();
        self
    }
    fn ctx(mut self, lengths: &[(&str, u64)]) -> Self {
        self.context_lengths = lengths.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        self
    }
    fn local(mut self) -> Self {
        self.auth_none = true;
        self.auto_select = false;
        self
    }
    fn signup(mut self, url: &str) -> Self {
        self.signup_url = url.to_string();
        self
    }

    /// The configured endpoint before explicit route overrides (`*_BASE_URL` wins).
    pub fn resolve_base_url(&self, paths: &Paths) -> String {
        if !self.base_url_env.is_empty()
            && let Some(v) = paths.secret(&self.base_url_env)
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
        self.base_url.clone()
    }

    /// Auth plus provider headers for one request.
    pub fn headers(&self, api_key: &str) -> Vec<(String, String)> {
        let mut headers = self.default_headers.clone();
        if !api_key.is_empty() && !self.auth_none && self.signing == Signing::None {
            let value = format!("{} {}", self.auth_scheme, api_key).trim().to_string();
            headers.push((self.auth_header.clone(), value));
        }
        headers
    }

    /// The first credential found in the profile's variables (`X`, then `X_2` .. `X_9`).
    pub fn find_key(&self, paths: &Paths, env_vars: &[String]) -> Option<(String, String)> {
        for base in env_vars {
            let mut names = vec![base.clone()];
            names.extend((2..=9).map(|n| format!("{base}_{n}")));
            for name in names {
                if let Some(v) = paths.secret(&name)
                    && !v.trim().is_empty()
                {
                    return Some((name, v.trim().to_string()));
                }
            }
        }
        None
    }

    /// True when the provider can be used without asking the user for anything.
    pub fn is_configured(&self, paths: &Paths) -> bool {
        if self.signing == Signing::AwsSigV4 {
            return paths.secret("AWS_ACCESS_KEY_ID").is_some()
                && paths.secret("AWS_SECRET_ACCESS_KEY").is_some();
        }
        self.auth_none
            || self.find_key(paths, &self.env_vars).is_some()
            || (self.supports_oauth() && crate::oauth::stored_token(&paths.home, &self.name).is_some())
    }

    /// The query instruction for `model` (longest matching prefix, case-insensitive).
    pub fn embedding_query_prefix(&self, model: &str) -> &str {
        let lowered = model.to_lowercase();
        self.embedding_query_prefixes
            .iter()
            .filter(|(k, _)| lowered.starts_with(&k.to_lowercase()))
            .max_by_key(|(k, _)| k.len())
            .map_or("", |(_, v)| v.as_str())
    }

    /// True when this provider can authenticate with an OAuth login.
    pub fn supports_oauth(&self) -> bool {
        self.oauth.as_ref().is_some_and(OAuthConfig::usable)
    }

    /// Context window for `model` from the profile (exact id, else longest prefix).
    pub fn context_length(&self, model: &str) -> Option<u64> {
        if let Some((_, v)) = self.context_lengths.iter().find(|(k, _)| k == model) {
            return Some(*v);
        }
        self.context_lengths
            .iter()
            .filter(|(k, _)| model.starts_with(k.as_str()))
            .max_by_key(|(k, _)| k.len())
            .map(|(_, v)| *v)
    }

    /// Declared rates for `model` (exact id, else longest prefix).
    pub fn model_pricing(&self, model: &str) -> Option<ModelPricing> {
        if let Some((_, p)) = self.model_pricing.iter().find(|(k, _)| k == model) {
            return Some(p.clone());
        }
        self.model_pricing
            .iter()
            .filter(|(k, _)| model.starts_with(k.as_str()))
            .max_by_key(|(k, _)| k.len())
            .map(|(_, p)| p.clone())
    }

    /// The wire protocol for `model`, unless the route overrides it. OpenAI's Codex models
    /// speak only the Responses API; unknown ids keep the profile's protocol.
    pub fn resolve_api_mode(&self, model: &str) -> String {
        if self.quirks == Quirks::OpenAI && (model == "gpt-5-codex" || model.starts_with("gpt-5-codex-")) {
            return API_MODE_RESPONSES.to_string();
        }
        self.api_mode.clone()
    }

    /// The default output limit for `model`.
    pub fn max_tokens(&self, model: &str) -> Option<u64> {
        if self.quirks == Quirks::Anthropic && model.contains("claude-") && !MANUAL_BUDGET.is_match(model) {
            return Some(ADAPTIVE_MAX_TOKENS);
        }
        self.default_max_tokens
    }

    /// The sampling temperature to send for `model`, or None to send none.
    pub fn resolve_temperature(&self, model: &str, requested: Option<f64>) -> Option<f64> {
        match self.quirks {
            Quirks::Anthropic => requested.filter(|_| MANUAL_BUDGET.is_match(model)),
            Quirks::Moonshot if model == "kimi-k2.6" => None,
            _ => requested,
        }
    }

    /// True when this route honours Anthropic-style `cache_control` breakpoints.
    pub fn wants_cache_markers(&self, model: &str) -> bool {
        match self.quirks {
            Quirks::Anthropic => true,
            Quirks::OpenRouter => model.starts_with("anthropic/") || model.contains("claude"),
            _ => false,
        }
    }

    /// Extra top-level request fields (reasoning config).
    pub fn extra_body(
        &self,
        model: &str,
        effort: &str,
        show_reasoning: bool,
        progress_updates: bool,
    ) -> Map<String, Value> {
        let mut out = Map::new();
        match self.quirks {
            Quirks::OpenAI => {
                if matches!(effort, "minimal" | "low" | "medium" | "high") {
                    out.insert("reasoning_effort".into(), json!(effort));
                }
            }
            Quirks::OpenRouter => {
                if effort == "none" {
                    out.insert("reasoning".into(), json!({"enabled": false}));
                } else if matches!(effort, "minimal" | "low" | "medium" | "high") {
                    out.insert("reasoning".into(), json!({"effort": effort}));
                }
            }
            Quirks::Anthropic => {
                anthropic_extra_body(&mut out, model, effort, show_reasoning, progress_updates)
            }
            _ => {}
        }
        out
    }

    /// Request fields that let Anthropic retry a declined request on another model itself.
    pub fn refusal_fallback_fields(&self, model: &str, base_url: &str) -> Map<String, Value> {
        let mut out = Map::new();
        if self.quirks == Quirks::Anthropic {
            let host = reqwest::Url::parse(base_url).ok().and_then(|u| u.host_str().map(str::to_string));
            if host.as_deref() == Some("api.anthropic.com") && SERVER_FALLBACK.is_match(model) {
                out.insert("fallbacks".into(), json!("default"));
            }
        }
        out
    }

    /// Headers one request needs because of what its body asks for (Anthropic betas).
    pub fn request_headers(&self, body: &Value) -> Vec<(String, String)> {
        if self.quirks != Quirks::Anthropic {
            return Vec::new();
        }
        let mut betas = Vec::new();
        if body.pointer("/thinking/display").and_then(Value::as_str) == Some("updates") {
            betas.push(PROGRESS_UPDATES_BETA);
        }
        let echoes_fallback = body["messages"].as_array().is_some_and(|ms| {
            ms.iter()
                .filter(|m| m["role"] == "assistant")
                .any(|m| m["content"].as_array().is_some_and(|bs| bs.iter().any(|b| b["type"] == "fallback")))
        });
        if body.get("fallbacks").and_then(Value::as_str) == Some("default") || echoes_fallback {
            betas.push(SERVER_FALLBACK_BETA);
        }
        if betas.is_empty() { Vec::new() } else { vec![("anthropic-beta".to_string(), betas.join(","))] }
    }

    /// The model listing endpoint.
    pub fn listing_url(&self, base_url: &str) -> String {
        if !self.models_url.is_empty() {
            return self.models_url.clone();
        }
        let base = if base_url.is_empty() { self.base_url.as_str() } else { base_url }.trim_end_matches('/');
        if self.api_mode == API_MODE_ANTHROPIC {
            if base.ends_with("/v1") { format!("{base}/models") } else { format!("{base}/v1/models") }
        } else {
            format!("{base}/models")
        }
    }
}

// ── Anthropic thinking rules (bundled plugin `anthropic/__init__.py`) ─────────────────────

pub(crate) static MANUAL_BUDGET: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"claude-(3|(opus|sonnet|haiku)-4-(0|1|5)(-|$)|(opus|sonnet)-4-20)").unwrap());
static PROGRESS_UPDATE_MODELS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"claude-(fable-5|mythos-5-1|opus-5-5|sonnet-5-5)(-|$)").unwrap());
static SERVER_FALLBACK: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"claude-(fable-5|mythos-5-1|opus-5|sonnet-5-5)(-|$)").unwrap());
static NO_XHIGH: Lazy<Regex> = Lazy::new(|| Regex::new(r"claude-(opus|sonnet)-4-6(-|$)").unwrap());
pub const PROGRESS_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
pub const SERVER_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
pub const ADAPTIVE_MAX_TOKENS: u64 = 64_000;

fn anthropic_extra_body(out: &mut Map<String, Value>, model: &str, effort: &str, show: bool, progress: bool) {
    if MANUAL_BUDGET.is_match(model) {
        let budget = match effort {
            "minimal" => Some(1024),
            "low" => Some(2048),
            "medium" => Some(8192),
            "high" => Some(16384),
            "xhigh" => Some(24000),
            "max" => Some(30000),
            _ => None,
        };
        if let Some(b) = budget {
            out.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": b}));
        }
        return;
    }
    let mut thinking = Map::new();
    thinking.insert("type".into(), json!("adaptive"));
    if show {
        thinking.insert("display".into(), json!("summarized"));
    } else if progress && PROGRESS_UPDATE_MODELS.is_match(model) {
        thinking.insert("display".into(), json!("updates"));
    }
    let mut level = match effort {
        "minimal" | "none" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    };
    if level == Some("xhigh") && NO_XHIGH.is_match(model) {
        level = Some("high");
    }
    match level {
        None => {
            if thinking.contains_key("display") {
                out.insert("thinking".into(), Value::Object(thinking));
            }
        }
        Some(level) => {
            out.insert("thinking".into(), Value::Object(thinking));
            out.insert("output_config".into(), json!({"effort": level}));
        }
    }
}

// ── the bundled profiles, in the Python registry's order ─────────────────────────────────

fn builtin() -> Vec<Profile> {
    let mut v = Vec::new();

    let mut anthropic =
        Profile::new("anthropic", "Anthropic", "Claude models through the native Messages API")
            .env(&["ANTHROPIC_API_KEY"])
            .url("https://api.anthropic.com", "ANTHROPIC_BASE_URL")
            .signup("https://console.anthropic.com/")
            .models(&["claude-fable-5-1", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"])
            .ctx(&[
                ("claude-fable-5", 1_000_000),
                ("claude-mythos-5", 1_000_000),
                ("claude-opus-5", 1_000_000),
                ("claude-sonnet-5-5", 1_000_000),
                ("claude-haiku-5-5", 1_000_000),
                ("claude-", 200_000),
            ]);
    anthropic.aliases = vec!["claude".into()];
    anthropic.api_mode = API_MODE_ANTHROPIC.into();
    anthropic.auth_header = "x-api-key".into();
    anthropic.auth_scheme = String::new();
    anthropic.default_max_tokens = Some(32_000);
    anthropic.quirks = Quirks::Anthropic;
    anthropic.model_pricing = crate::pricing::anthropic_table();
    v.push(anthropic);

    let mut azure =
        Profile::new("azure", "Azure OpenAI", "Azure OpenAI deployment (resource URL + API version)")
            .env(&["AZURE_OPENAI_API_KEY"])
            .url("", "AZURE_OPENAI_ENDPOINT");
    azure.auth_header = "api-key".into();
    azure.auth_scheme = String::new();
    azure.auto_select = false;
    azure.supports_model_listing = false;
    azure.quirks = Quirks::Azure;
    v.push(azure);

    let mut bedrock = Profile::new("bedrock", "AWS Bedrock", "AWS Bedrock Chat Completions (SigV4)").env(&[
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
    ]);
    bedrock.signing = Signing::AwsSigV4;
    bedrock.auto_select = false;
    bedrock.supports_model_listing = false;
    v.push(bedrock);

    let mut custom = Profile::new(
        "custom",
        "Custom endpoint",
        "Any OpenAI-compatible server (vLLM, LM Studio, llama.cpp, a proxy)",
    )
    .env(&["CUSTOM_API_KEY"])
    .url("", "CUSTOM_BASE_URL");
    custom.auto_select = false;
    v.push(custom);

    let mut dashscope =
        Profile::new("dashscope", "Qwen (Alibaba Model Studio)", "Qwen models on Alibaba Cloud Model Studio")
            .env(&["DASHSCOPE_API_KEY"])
            .url("https://dashscope-intl.aliyuncs.com/compatible-mode/v1", "DASHSCOPE_BASE_URL")
            .signup("https://www.alibabacloud.com/help/en/model-studio/get-api-key")
            .models(&["qwen-plus"]);
    dashscope.aliases = vec!["qwen".into()];
    dashscope.auto_select = false;
    v.push(dashscope);

    v.push(
        Profile::new("deepseek", "DeepSeek", "DeepSeek API")
            .env(&["DEEPSEEK_API_KEY"])
            .url("https://api.deepseek.com/v1", "DEEPSEEK_BASE_URL")
            .signup("https://platform.deepseek.com/api_keys"),
    );
    v.push(
        Profile::new("fireworks", "Fireworks", "Fireworks API")
            .env(&["FIREWORKS_API_KEY"])
            .url("https://api.fireworks.ai/inference/v1", "FIREWORKS_BASE_URL")
            .models(&["accounts/fireworks/models/llama-v3p3-70b-instruct"])
            .ctx(&[("accounts/fireworks/models/llama-v3p3-70b-instruct", 131_072)]),
    );
    let mut gemini = Profile::new("gemini", "Google Gemini", "Gemini models (OpenAI-compatible endpoint)")
        .env(&["GEMINI_API_KEY", "GOOGLE_API_KEY"])
        .url("https://generativelanguage.googleapis.com/v1beta/openai", "GEMINI_BASE_URL")
        .signup("https://aistudio.google.com/apikey");
    gemini.aliases = vec!["google".into()];
    v.push(gemini);
    v.push(
        Profile::new("groq", "Groq", "Groq API")
            .env(&["GROQ_API_KEY"])
            .url("https://api.groq.com/openai/v1", "GROQ_BASE_URL")
            .models(&["llama-3.3-70b-versatile"])
            .ctx(&[("llama-3.3-70b-versatile", 131_072)]),
    );
    v.push(
        Profile::new("lmstudio", "LM Studio", "LM Studio local server (no authentication)")
            .url("http://localhost:1234/v1", "LMSTUDIO_BASE_URL")
            .local(),
    );
    v.push(
        Profile::new("mistral", "Mistral", "Mistral API")
            .env(&["MISTRAL_API_KEY"])
            .url("https://api.mistral.ai/v1", "MISTRAL_BASE_URL")
            .models(&["mistral-small-2603"])
            .ctx(&[("mistral-small-2603", 256_000)]),
    );
    let mut mock = Profile::new(
        "mock",
        "Mock (offline)",
        "Deterministic offline replies for demos and end-to-end tests",
    )
    .models(&["mock-1"])
    .ctx(&[("mock-", 32_000)])
    .local();
    mock.api_mode = API_MODE_MOCK.into();
    mock.supports_model_listing = false;
    mock.default_model = "mock-1".into();
    v.push(mock);
    let mut moonshot = Profile::new("moonshot", "Moonshot", "Moonshot API")
        .env(&["MOONSHOT_API_KEY"])
        .url("https://api.moonshot.ai/v1", "MOONSHOT_BASE_URL")
        .models(&["kimi-k2.6"])
        .ctx(&[("kimi-k2.6", 256_000)]);
    moonshot.quirks = Quirks::Moonshot;
    v.push(moonshot);
    v.push(
        Profile::new("nvidia", "NVIDIA", "NVIDIA API")
            .env(&["NVIDIA_API_KEY"])
            .url("https://integrate.api.nvidia.com/v1", "NVIDIA_BASE_URL")
            .models(&["meta/llama-3.3-70b-instruct"])
            .ctx(&[("meta/llama-3.3-70b-instruct", 128_000)]),
    );
    v.push(
        Profile::new("ollama", "Ollama (local)", "Models served locally by Ollama")
            .url("http://localhost:11434/v1", "OLLAMA_BASE_URL")
            .signup("https://ollama.com/download")
            .local(),
    );
    let mut openai = Profile::new("openai", "OpenAI", "OpenAI API")
        .env(&["OPENAI_API_KEY"])
        .url("https://api.openai.com/v1", "OPENAI_BASE_URL")
        .signup("https://platform.openai.com/api-keys");
    openai.max_tokens_param = "max_completion_tokens".into();
    openai.quirks = Quirks::OpenAI;
    v.push(openai);
    let mut openrouter =
        Profile::new("openrouter", "OpenRouter", "One key, many models (routes to the vendor)")
            .env(&["OPENROUTER_API_KEY"])
            .url("https://openrouter.ai/api/v1", "OPENROUTER_BASE_URL")
            .signup("https://openrouter.ai/keys");
    openrouter.default_headers =
        vec![("HTTP-Referer".into(), "https://github.com/".into()), ("X-Title".into(), "C-lite".into())];
    openrouter.quirks = Quirks::OpenRouter;
    openrouter.oauth = Some(OAuthConfig {
        flow: "pkce".into(),
        authorize_url: "https://openrouter.ai/auth".into(),
        token_url: "https://openrouter.ai/api/v1/auth/keys".into(),
        redirect_path: "/callback".into(),
        style: OAuthStyle::OpenRouter,
        ..OAuthConfig::default()
    });
    v.push(openrouter);
    v.push(
        Profile::new("together", "Together", "Together API")
            .env(&["TOGETHER_API_KEY"])
            .url("https://api.together.ai/v1", "TOGETHER_BASE_URL")
            .models(&["meta-llama/Llama-3.3-70B-Instruct-Turbo"])
            .ctx(&[("meta-llama/Llama-3.3-70B-Instruct-Turbo", 131_072)]),
    );
    v.push(
        Profile::new("vllm", "vLLM", "vLLM local server (no authentication)")
            .url("http://localhost:8000/v1", "VLLM_BASE_URL")
            .local(),
    );
    let mut vertex = Profile::new("vertex", "Google Vertex", "Google Vertex service-account JSON")
        .env(&["GOOGLE_SERVICE_ACCOUNT_JSON"]);
    vertex.signing = Signing::GoogleServiceAccount;
    vertex.auto_select = false;
    vertex.supports_model_listing = false;
    v.push(vertex);
    v.push(
        Profile::new("xai", "xAI", "xAI API")
            .env(&["XAI_API_KEY"])
            .url("https://api.x.ai/v1", "XAI_BASE_URL")
            .models(&["grok-4.7"])
            .ctx(&[("grok-4.7", 500_000)]),
    );
    v.push(
        Profile::new("zai", "Z.ai", "Z.ai API")
            .env(&["ZAI_API_KEY"])
            .url("https://api.z.ai/api/paas/v4", "ZAI_BASE_URL")
            .models(&["glm-4.7"])
            .ctx(&[("glm-4.7", 200_000)]),
    );
    v
}

const QWEN3_QUERY: &str = "Instruct: Given a user message, retrieve stored notes and past conversation passages relevant to it\nQuery:";

/// What each built-in provider serves on its `/embeddings` route.
fn with_embeddings(mut profiles: Vec<Profile>) -> Vec<Profile> {
    let qwen3 = |keys: &[&str]| keys.iter().map(|k| (k.to_string(), QWEN3_QUERY.to_string())).collect();
    for p in &mut profiles {
        let (models, batch): (&[&str], usize) = match p.name.as_str() {
            "openai" => (&["text-embedding-3-small", "text-embedding-3-large"], 64),
            "mistral" => (&["mistral-embed", "codestral-embed"], 32),
            "dashscope" => (&["text-embedding-v4", "text-embedding-v3"], 10),
            "ollama" => (&["qwen3-embedding:0.6b", "nomic-embed-text"], 64),
            _ => (&[], 64),
        };
        p.embedding_models = models.iter().map(|m| m.to_string()).collect();
        p.default_embedding_model = models.first().map(|m| m.to_string()).unwrap_or_default();
        p.embedding_batch_size = batch;
        match p.name.as_str() {
            "mistral" => p.embedding_dimensions_param = "output_dimension".into(),
            "ollama" => {
                p.embedding_dimensions_param = String::new();
                p.embedding_query_prefixes = qwen3(&["qwen3-embedding"]);
            }
            "custom" | "lmstudio" | "vllm" => {
                p.embedding_query_prefixes = qwen3(&["qwen/qwen3-embedding", "qwen3-embedding"]);
            }
            _ => {}
        }
    }
    profiles
}

static BUILTIN: Lazy<Vec<Profile>> = Lazy::new(|| with_embeddings(builtin()));

fn as_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Named providers from `config.yaml`: any OpenAI-compatible (or Anthropic) endpoint.
fn config_layer(config: &Config) -> Vec<Profile> {
    let Some(Value::Object(section)) = config.get_json("providers") else { return Vec::new() };
    let mut out = Vec::new();
    for (name, spec) in section {
        let Value::Object(spec) = spec else { continue };
        let base_url = as_str(spec.get("base_url"));
        if base_url.is_empty() {
            continue;
        }
        let (names, lengths): (Vec<String>, Vec<(String, u64)>) = match spec.get("models") {
            Some(Value::Array(list)) => {
                (list.iter().map(|m| as_str(Some(m))).filter(|m| !m.is_empty()).collect(), vec![])
            }
            Some(Value::Object(map)) => (
                map.keys().cloned().collect(),
                map.iter()
                    .filter_map(|(k, meta)| {
                        meta.get("context_length").and_then(Value::as_u64).map(|n| (k.clone(), n))
                    })
                    .collect(),
            ),
            _ => (vec![], vec![]),
        };
        let key_env = as_str(spec.get("api_key_env"));
        let display = as_str(spec.get("display_name"));
        let mut p = Profile::new(
            &name,
            if display.is_empty() { &name } else { &display },
            "Custom endpoint from config.yaml",
        );
        let mode = as_str(spec.get("api_mode"));
        p.api_mode = if mode.is_empty() { API_MODE_CHAT_COMPLETIONS.into() } else { mode };
        if p.api_mode == API_MODE_ANTHROPIC {
            p.quirks = Quirks::Anthropic;
            p.auth_header = "x-api-key".into();
            p.auth_scheme = String::new();
        }
        p.base_url = base_url.trim_end_matches('/').to_string();
        p.auth_none = key_env.is_empty();
        if !key_env.is_empty() {
            p.env_vars = vec![key_env];
        }
        let default_model = as_str(spec.get("default_model"));
        p.default_model =
            if default_model.is_empty() { names.first().cloned().unwrap_or_default() } else { default_model };
        p.fallback_models = names;
        p.context_lengths = lengths;
        if let Some(Value::Object(h)) = spec.get("headers") {
            p.default_headers = h.iter().map(|(k, v)| (k.clone(), as_str(Some(v)))).collect();
        }
        p.supports_model_listing =
            spec.get("supports_model_listing").and_then(Value::as_bool).unwrap_or(true);
        p.auto_select = false;
        p.grouped_models = spec.get("grouped_models").and_then(Value::as_bool).unwrap_or(false);
        if let Some(Value::Object(o)) = spec.get("oauth") {
            p.oauth = Some(oauth_from_config(o));
            p.auth_none = false; // the OAuth login is the credential
        }
        p.from_config = true;
        out.push(p);
    }
    out
}

/// An `oauth:` block of a config provider (clite-rust has no provider plugins, so this is
/// where a provider with its own OAuth app is declared). Secrets stay out of config.yaml: a
/// confidential client names the variable that holds its secret (`client_secret_env`).
fn oauth_from_config(o: &Map<String, Value>) -> OAuthConfig {
    let s = |k: &str| as_str(o.get(k));
    let scopes = match o.get("scopes") {
        Some(Value::Array(list)) => list.iter().map(|v| as_str(Some(v))).filter(|v| !v.is_empty()).collect(),
        Some(Value::String(text)) => text.split_whitespace().map(str::to_string).collect(),
        _ => Vec::new(),
    };
    OAuthConfig {
        flow: s("flow"),
        client_id: s("client_id"),
        client_secret: String::new(),
        client_secret_env: s("client_secret_env"),
        authorize_url: s("authorize_url"),
        token_url: s("token_url"),
        device_code_url: s("device_code_url"),
        scopes,
        redirect_path: s("redirect_path"),
        callback_port: o.get("callback_port").and_then(Value::as_u64).unwrap_or(0).min(65535) as u16,
        audience: s("audience"),
        style: OAuthStyle::Standard,
        extra_auth_params: Vec::new(),
    }
}

/// Every known provider: bundled first, then config providers (a config name replaces a
/// bundled one in place, as a Python dict update does).
pub fn list_profiles(config: &Config) -> Vec<Profile> {
    let mut merged: Vec<Profile> = BUILTIN.clone();
    for p in config_layer(config) {
        if let Some(existing) = merged.iter_mut().find(|e| e.name == p.name) {
            *existing = p;
        } else {
            merged.push(p);
        }
    }
    merged
}

/// A provider by name or alias (case-insensitive); None when unknown.
pub fn get_profile(name: &str, config: &Config) -> Option<Profile> {
    let wanted = name.trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let all = list_profiles(config);
    if let Some(p) = all.iter().find(|p| p.name == wanted) {
        return Some(p.clone());
    }
    all.into_iter().find(|p| p.aliases.iter().any(|a| a.to_lowercase() == wanted))
}

/// `(scheme, host, port)` of a URL, for "the key stays on its own origin".
pub fn origin(url: &str) -> Option<(String, String, u16)> {
    let u = reqwest::Url::parse(url).ok()?;
    Some((u.scheme().to_lowercase(), u.host_str()?.to_lowercase(), u.port_or_known_default()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_profiles_and_aliases() {
        let c = Config::default();
        let names: Vec<String> = list_profiles(&c).into_iter().map(|p| p.name).collect();
        for n in ["anthropic", "openai", "openrouter", "deepseek", "gemini", "ollama", "custom", "mock"] {
            assert!(names.contains(&n.to_string()), "{n}");
        }
        assert_eq!(get_profile("Claude", &c).unwrap().name, "anthropic");
        assert_eq!(get_profile("google", &c).unwrap().name, "gemini");
        assert!(get_profile("nope", &c).is_none());
    }

    #[test]
    fn context_length_prefers_the_longest_prefix() {
        let p = get_profile("anthropic", &Config::default()).unwrap();
        assert_eq!(p.context_length("claude-opus-5-5"), Some(1_000_000));
        assert_eq!(p.context_length("claude-3-haiku"), Some(200_000));
        assert_eq!(p.context_length("gpt"), None);
    }

    #[test]
    fn config_defines_named_providers() {
        let c = Config::from_yaml(
            "providers:\n  lab:\n    base_url: http://gpu:8000/v1/\n    api_key_env: LAB_KEY\n    models:\n      big: {context_length: 65536}\n      small: {}\n",
        )
        .unwrap();
        let p = get_profile("lab", &c).unwrap();
        assert_eq!(p.base_url, "http://gpu:8000/v1");
        assert_eq!(p.env_vars, vec!["LAB_KEY"]);
        assert_eq!(p.default_model, "big");
        assert_eq!(p.context_length("big"), Some(65536));
        assert!(!p.auto_select && p.from_config);
    }

    #[test]
    fn anthropic_thinking_shapes() {
        let p = get_profile("anthropic", &Config::default()).unwrap();
        let manual = p.extra_body("claude-sonnet-4-5", "high", false, true);
        assert_eq!(manual["thinking"], json!({"type": "enabled", "budget_tokens": 16384}));
        let adaptive = p.extra_body("claude-opus-5-5", "medium", false, true);
        assert_eq!(adaptive["thinking"], json!({"type": "adaptive", "display": "updates"}));
        assert_eq!(adaptive["output_config"], json!({"effort": "medium"}));
        assert!(p.extra_body("claude-haiku-5-5", "", false, true).is_empty());
        let shown = p.extra_body("claude-opus-5-5", "", true, true);
        assert_eq!(shown["thinking"]["display"], "summarized");
        assert_eq!(p.extra_body("claude-opus-4-6", "xhigh", false, true)["output_config"]["effort"], "high");
        assert_eq!(p.max_tokens("claude-opus-5-5"), Some(64_000));
        assert_eq!(p.max_tokens("claude-opus-4-1"), Some(32_000));
        assert_eq!(p.max_tokens("glm-4.6"), Some(32_000));
        assert_eq!(p.resolve_temperature("claude-opus-5-5", Some(0.3)), None);
        assert_eq!(p.resolve_temperature("claude-3-5-sonnet", Some(0.3)), Some(0.3));
        assert_eq!(
            p.refusal_fallback_fields("claude-opus-5-5", "https://api.anthropic.com")["fallbacks"],
            "default"
        );
        assert!(p.refusal_fallback_fields("claude-opus-5-5", "https://gw.example/v1").is_empty());
    }

    #[test]
    fn origins() {
        assert_eq!(origin("https://a.b/v1"), Some(("https".into(), "a.b".into(), 443)));
        assert_ne!(origin("http://a.b/v1"), origin("https://a.b/v1"));
    }
}
