//! Model providers for clite-rust: OpenAI-compatible Chat Completions, the Anthropic Messages
//! API and the offline mock, with route resolution (mirrors `clite/providers/runtime.py`).
//!
//! `build_provider` returns the plain provider for a route. Retries and fallback live in the
//! agent loop, which reads [`ProviderError::is_retryable`] and [`fallback_routes`] so it can
//! tell the user what it is doing.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use clite_core::{
    CancellationToken, ChatRequest, ChunkFn, Config, NormalizedResponse, Paths, Provider, ProviderError,
    async_trait,
};

pub mod anthropic;
pub mod chat_completions;
pub mod embeddings;
pub mod endpoint;
pub mod errors;
pub mod http;
pub mod loopback;
pub mod mock;
pub mod oauth;
pub mod pricing;
pub mod registry;
pub mod responses;
pub mod sigv4;
pub mod sse;
pub mod vertex;
pub mod wire;

pub use endpoint::Endpoint;
pub use mock::MockProvider;
pub use pricing::{ModelPricing, estimate_cost, format_cost, resolve_model_pricing};
pub use registry::{
    API_MODE_ANTHROPIC, API_MODE_CHAT_COMPLETIONS, API_MODE_MOCK, API_MODE_RESPONSES, Profile, Signing,
    get_profile, list_profiles,
};

/// Used when nothing knows the window. Conservative: too large makes compression fire late.
pub const DEFAULT_CONTEXT_LENGTH: u64 = 128_000;
pub const MIN_CONTEXT_LENGTH: u64 = 16_000;

/// A resolved model route: which provider and model answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    /// "chat_completions" | "anthropic_messages" | "responses" | "mock"
    pub api_mode: String,
}

/// Information about a known provider (for `/provider` and the model picker).
#[derive(Debug, Clone)]
pub struct ProviderInfo {
    pub name: String,
    pub display_name: String,
    pub configured: bool,
    pub models: Vec<String>,
    pub default_model: String,
}

// ── config access ────────────────────────────────────────────────────────────────────────

/// The `model:` section; `model: some/model` (a plain string) is the short form of `default`.
#[derive(Debug, Default, Clone)]
struct ModelSection {
    provider: String,
    default: String,
    base_url: String,
    api_mode: String,
    api_key_env: String,
}

fn model_section(config: &Config) -> ModelSection {
    match config.get("model") {
        Some(serde_yaml::Value::String(s)) => {
            ModelSection { default: s.trim().to_string(), ..Default::default() }
        }
        Some(serde_yaml::Value::Mapping(_)) => ModelSection {
            provider: config.get_str("model.provider").trim().to_string(),
            default: config.get_str("model.default").trim().to_string(),
            base_url: config.get_str("model.base_url").trim().to_string(),
            api_mode: config.get_str("model.api_mode").trim().to_string(),
            api_key_env: config.get_str("model.api_key_env").trim().to_string(),
        },
        _ => ModelSection::default(),
    }
}

fn auto_select(paths: &Paths, config: &Config) -> Option<Profile> {
    list_profiles(config).into_iter().find(|p| p.auto_select && !p.auth_none && p.is_configured(paths))
}

/// The provider whose settings the config's `model:` section holds.
fn config_owner(paths: &Paths, config: &Config, section: &ModelSection) -> Option<Profile> {
    if !section.provider.is_empty() && section.provider != "auto" {
        get_profile(&section.provider, config)
    } else {
        auto_select(paths, config)
    }
}

/// Whether the config's base_url/api_mode/model settings belong to `profile`.
fn config_applies(paths: &Paths, config: &Config, explicit: bool, profile: &Profile) -> bool {
    if !explicit {
        return true;
    }
    config_owner(paths, config, &model_section(config)).is_some_and(|owner| owner.name == profile.name)
}

fn home_hint(paths: &Paths) -> String {
    paths.env_file().display().to_string()
}

/// The credential for `profile` at `base_url`, or a message saying which variable to set.
/// A vendor key stays on its own scheme, host and port; another endpoint needs an explicitly
/// named variable (`model.api_key_env`).
/// Where a route's credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialSource {
    None,
    Key,
    OAuth,
}

fn credential(
    paths: &Paths,
    profile: &Profile,
    base_url: &str,
    override_env: &str,
) -> Result<String, String> {
    credential_with_source(paths, profile, base_url, override_env).map(|(k, _)| k)
}

fn credential_with_source(
    paths: &Paths,
    profile: &Profile,
    base_url: &str,
    override_env: &str,
) -> Result<(String, CredentialSource), String> {
    if profile.auth_none {
        return Ok((String::new(), CredentialSource::None));
    }
    if profile.signing != Signing::None {
        return signed_credential(paths, profile, base_url, override_env).map(|c| (c, CredentialSource::Key));
    }
    let native = profile.resolve_base_url(paths);
    let vendor = if profile.base_url.is_empty() { native } else { profile.base_url.clone() };
    let same_origin = vendor.is_empty() || registry::origin(base_url) == registry::origin(&vendor);
    let env_vars: Vec<String> = if !override_env.is_empty() {
        vec![override_env.to_string()]
    } else if same_origin {
        profile.env_vars.clone()
    } else {
        Vec::new()
    };
    if let Some((_, key)) = profile.find_key(paths, &env_vars) {
        return Ok((key, CredentialSource::Key));
    }
    // A logged-in OAuth token, on the provider's own origin. One that needs a refresh is
    // refreshed right before the request that uses it.
    if (same_origin || !override_env.is_empty())
        && profile.supports_oauth()
        && let Some((token, _)) = oauth::stored_token(&paths.home, &profile.name)
    {
        return Ok((token, CredentialSource::OAuth));
    }
    let names = if !override_env.is_empty() {
        override_env.to_string()
    } else if profile.env_vars.is_empty() {
        "an API key".to_string()
    } else {
        profile.env_vars.join(" or ")
    };
    let hint = if same_origin || !override_env.is_empty() {
        ""
    } else {
        " (the provider's own key is not sent to a different host; set model.api_key_env)"
    };
    let login = if profile.supports_oauth() {
        format!(" (or run `clite-rust auth login {}`)", profile.name)
    } else {
        String::new()
    };
    Err(format!(
        "Provider '{}' needs {names} in .env{hint}{login}. Put it in {} or the environment, or run with `--provider mock` to try clite-rust offline.",
        profile.display_name,
        home_hint(paths)
    ))
}

/// The credential JSON a signed provider (Bedrock, Vertex) carries as its key. A JSON given
/// whole through `model.api_key_env` works with any endpoint; one assembled from the standard
/// variables only with the vendor's own endpoint shape.
fn signed_credential(
    paths: &Paths,
    profile: &Profile,
    base_url: &str,
    override_env: &str,
) -> Result<String, String> {
    let explicit = if override_env.is_empty() { None } else { paths.secret(override_env) };
    match profile.signing {
        Signing::AwsSigV4 => {
            if let Some(raw) = explicit {
                sigv4::AwsCredentials::parse(raw.trim())?;
                return Ok(raw.trim().to_string());
            }
            let region = sigv4::region_of(base_url)?;
            let (Some(access_key), Some(secret_key)) =
                (paths.secret("AWS_ACCESS_KEY_ID"), paths.secret("AWS_SECRET_ACCESS_KEY"))
            else {
                return Err(format!(
                    "Set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in {} or the environment; temporary credentials also need AWS_SESSION_TOKEN.",
                    home_hint(paths)
                ));
            };
            let creds = sigv4::AwsCredentials {
                access_key: access_key.trim().to_string(),
                secret_key: secret_key.trim().to_string(),
                region,
                session_token: paths.secret("AWS_SESSION_TOKEN").map(|t| t.trim().to_string()),
            };
            Ok(creds.to_json())
        }
        Signing::GoogleServiceAccount => {
            if explicit.is_none() {
                vertex::validate_endpoint(base_url)?;
            }
            let raw = explicit.or_else(|| paths.secret("GOOGLE_SERVICE_ACCOUNT_JSON")).unwrap_or_default();
            vertex::parse_account(raw.trim())?;
            Ok(raw.trim().to_string())
        }
        Signing::None => Ok(String::new()),
    }
}

struct Resolved {
    route: Route,
}

fn resolve_full(
    paths: &Paths,
    config: &Config,
    provider: Option<&str>,
    model: Option<&str>,
) -> anyhow::Result<Resolved> {
    let provider = provider.map(str::trim).filter(|p| !p.is_empty());
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    let section = model_section(config);
    let requested = provider.unwrap_or(section.provider.as_str());
    let profile = if !requested.is_empty() && requested != "auto" {
        get_profile(requested, config).ok_or_else(|| {
            let known: Vec<String> = list_profiles(config).into_iter().map(|p| p.name).collect();
            anyhow::anyhow!("Unknown provider '{requested}'. Known providers: {}", known.join(", "))
        })?
    } else {
        auto_select(paths, config).ok_or_else(|| {
            anyhow::anyhow!(
                "No model provider is configured. Put an API key in {} or the environment (for example \
                 OPENROUTER_API_KEY=..., ANTHROPIC_API_KEY=... or OPENAI_API_KEY=...) and choose a model with \
                 `--model` or model.default in config.yaml, or run with `--provider mock` to try clite-rust offline.",
                home_hint(paths)
            )
        })?
    };
    let applies = config_applies(paths, config, provider.is_some(), &profile);
    let config_base = if applies { section.base_url.clone() } else { String::new() };
    let base_url = if !config_base.is_empty() { config_base } else { profile.resolve_base_url(paths) }
        .trim_end_matches('/')
        .to_string();
    if base_url.is_empty() && profile.api_mode != API_MODE_MOCK {
        let var = if profile.base_url_env.is_empty() {
            "a base_url".to_string()
        } else {
            profile.base_url_env.clone()
        };
        anyhow::bail!(
            "Provider '{}' has no base URL. Set model.base_url in config.yaml or {var}.",
            profile.name
        );
    }
    let override_env = if applies { section.api_key_env.as_str() } else { "" };
    credential(paths, &profile, &base_url, override_env).map_err(anyhow::Error::msg)?;
    let config_model = if applies { section.default.as_str() } else { "" };
    let model = model
        .unwrap_or(if config_model.is_empty() { profile.default_model.as_str() } else { config_model })
        .trim()
        .to_string();
    if model.is_empty() {
        anyhow::bail!(
            "No model selected for provider '{}'. Choose one with `--model` or set model.default in config.yaml.",
            profile.name
        );
    }
    let mut api_mode = if applies { section.api_mode.clone() } else { String::new() };
    if base_url.ends_with("/anthropic") {
        api_mode = API_MODE_ANTHROPIC.to_string(); // the convention for Anthropic-compatible proxies
    }
    if api_mode.is_empty() {
        api_mode = profile.resolve_api_mode(&model);
    }
    Ok(Resolved { route: Route { provider: profile.name.clone(), model, base_url, api_mode } })
}

/// Resolve which provider/model to use from config + overrides (CLI flags, /model).
///
/// Precedence: explicit arguments, then config (`model.provider`, `model.default`), then the
/// first provider with credentials. Fails with a message that says what to set.
pub fn resolve_route(
    paths: &Paths,
    config: &Config,
    provider: Option<&str>,
    model: Option<&str>,
) -> anyhow::Result<Route> {
    resolve_full(paths, config, provider, model).map(|r| r.route)
}

/// The offline mock route.
pub fn mock_route() -> Route {
    Route {
        provider: "mock".into(),
        model: mock::DEFAULT_MODEL.into(),
        base_url: String::new(),
        api_mode: API_MODE_MOCK.into(),
    }
}

/// Routes for `fallback_providers`, skipping entries that cannot be resolved right now.
pub fn fallback_routes(paths: &Paths, config: &Config) -> Vec<Route> {
    let Some(Value::Array(entries)) = config.get_json("fallback_providers") else { return Vec::new() };
    entries
        .iter()
        .filter_map(|entry| {
            let provider = entry.get("provider").and_then(Value::as_str).filter(|p| !p.trim().is_empty())?;
            let model = entry.get("model").and_then(Value::as_str);
            // Resolved as an explicit request so the primary route's base_url never leaks in.
            resolve_route(paths, config, Some(provider), model).ok()
        })
        .collect()
}

/// A provider that talks HTTP (Chat Completions or Anthropic Messages).
pub struct HttpProvider {
    endpoint: Endpoint,
    client: reqwest::Client,
    /// The service-account access token (Vertex), reused until shortly before it expires.
    google_token: tokio::sync::Mutex<Option<vertex::CachedToken>>,
}

impl HttpProvider {
    pub fn new(endpoint: Endpoint) -> Result<Self, ProviderError> {
        if ![API_MODE_CHAT_COMPLETIONS, API_MODE_ANTHROPIC, API_MODE_RESPONSES]
            .contains(&endpoint.api_mode.as_str())
        {
            return Err(ProviderError::Config(format!(
                "api_mode '{}' is not supported by clite-rust (use chat_completions, anthropic_messages or responses)",
                endpoint.api_mode
            )));
        }
        if endpoint.profile.signing != Signing::None && endpoint.api_mode != API_MODE_CHAT_COMPLETIONS {
            return Err(ProviderError::Config(format!(
                "{} supports the OpenAI-compatible chat_completions endpoint only, not '{}'.",
                endpoint.profile.display_name, endpoint.api_mode
            )));
        }
        let client = http::build_client(&endpoint.base_url)?;
        Ok(HttpProvider { endpoint, client, google_token: tokio::sync::Mutex::new(None) })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The exact HTTP request one call would send (debugging, tests).
    pub fn build_request(
        &self,
        request: &ChatRequest,
        stream: bool,
    ) -> Result<http::HttpRequest, ProviderError> {
        match self.endpoint.api_mode.as_str() {
            API_MODE_ANTHROPIC => anthropic::build_request(&self.endpoint, request, stream),
            API_MODE_RESPONSES => responses::build_request(&self.endpoint, request, stream),
            _ => chat_completions::build_request(&self.endpoint, request, stream),
        }
    }
}

impl HttpProvider {
    async fn google_token(&self, cancel: &CancellationToken) -> Result<String, ProviderError> {
        let mut cached = self.google_token.lock().await;
        if let Some(t) = cached.as_ref().filter(|t| t.until > std::time::Instant::now()) {
            return Ok(t.token.clone());
        }
        let url = self.endpoint.token_url.as_deref().unwrap_or(vertex::TOKEN_URL);
        let fresh = vertex::exchange(&self.client, url, &self.endpoint.api_key, cancel).await?;
        let token = fresh.token.clone();
        *cached = Some(fresh);
        Ok(token)
    }
}

#[async_trait]
impl Provider for HttpProvider {
    fn name(&self) -> &str {
        &self.endpoint.provider
    }

    async fn complete(
        &self,
        request: &ChatRequest,
        on_chunk: ChunkFn<'_>,
        cancel: &CancellationToken,
    ) -> Result<NormalizedResponse, ProviderError> {
        let owned;
        let request = if request.model.is_empty() {
            let mut r = request.clone();
            r.model = self.endpoint.model.clone();
            owned = r;
            &owned
        } else {
            request
        };
        let mut taken: HashSet<String> = wire::history_ids(&request.messages);
        let mut http_request = self.build_request(request, true)?;
        if let Some(home) = &self.endpoint.oauth_home {
            let profile = &self.endpoint.profile;
            let token = oauth::valid_token(home, profile).await.ok_or_else(|| {
                ProviderError::Config(format!(
                    "The OAuth login for {} expired. Run `clite-rust auth login {}`.",
                    profile.display_name, profile.name
                ))
            })?;
            if token != self.endpoint.api_key {
                http::set_header(
                    &mut http_request,
                    &profile.auth_header,
                    format!("{} {token}", profile.auth_scheme).trim(),
                );
            }
        }
        match self.endpoint.profile.signing {
            Signing::None => {}
            Signing::AwsSigV4 => {
                sigv4::authenticate(&mut http_request, &self.endpoint.api_key, chrono::Utc::now())
                    .map_err(ProviderError::Config)?;
            }
            Signing::GoogleServiceAccount => {
                let token = self.google_token(cancel).await?;
                http::set_header(&mut http_request, "Authorization", &format!("Bearer {token}"));
            }
        }
        let mut acc: Box<dyn http::Accumulator> = match self.endpoint.api_mode.as_str() {
            API_MODE_ANTHROPIC => Box::new(anthropic::AnthropicAccumulator::new(&request.model)),
            API_MODE_RESPONSES => Box::new(responses::ResponsesAccumulator::new(&request.model)),
            _ => Box::new(chat_completions::ChatAccumulator::new(&request.model, taken.clone())),
        };
        let mut response = http::stream(
            &self.client,
            &http_request,
            request.params.timeout_secs,
            cancel,
            acc.as_mut(),
            on_chunk,
        )
        .await
        .inspect_err(|e| {
            // A refused token is not reused: the next attempt trades a fresh assertion.
            if matches!(e, ProviderError::Http { status: 401, .. })
                && self.endpoint.profile.signing == Signing::GoogleServiceAccount
                && let Ok(mut cached) = self.google_token.try_lock()
            {
                *cached = None;
            }
        })?;
        if response.model.is_empty() {
            response.model = request.model.clone();
        }
        wire::ensure_unique_ids(&mut response, &mut taken);
        Ok(response)
    }

    fn context_length(&self, model: &str) -> Option<u64> {
        self.endpoint.profile.context_length(model)
    }
}

/// Build the plain provider for a route (no retry or fallback wrapping: the agent loop does
/// both, so it can report them).
pub fn build_provider(paths: &Paths, config: &Config, route: &Route) -> anyhow::Result<Arc<dyn Provider>> {
    if route.api_mode == API_MODE_MOCK {
        return Ok(Arc::new(MockProvider::new(&route.provider)));
    }
    let profile = match get_profile(&route.provider, config) {
        Some(p) => p,
        None => {
            // A route made by hand for an endpoint no profile knows: keyless, plain.
            let mut p = get_profile("custom", config).expect("custom profile");
            p.name = route.provider.clone();
            p.display_name = route.provider.clone();
            p.auth_none = true;
            p
        }
    };
    let section = model_section(config);
    let applies = config_owner(paths, config, &section).is_some_and(|o| o.name == profile.name);
    let override_env = if applies { section.api_key_env.as_str() } else { "" };
    let (api_key, source) =
        credential_with_source(paths, &profile, &route.base_url, override_env).map_err(anyhow::Error::msg)?;
    let mut endpoint = Endpoint::new(profile, &route.model, &route.base_url, &api_key);
    if source == CredentialSource::OAuth {
        endpoint.oauth_home = Some(paths.home.clone());
    }
    endpoint.api_mode = route.api_mode.clone();
    endpoint.provider = route.provider.clone();
    endpoint.config_max_tokens =
        if applies { config.get_u64("model.max_tokens").filter(|n| *n > 0) } else { None };
    let ttl = config.get_str("prompt_caching.cache_ttl");
    endpoint.cache_ttl = if ttl.is_empty() { "5m".into() } else { ttl };
    endpoint.progress_updates = config.get_bool("display.progress_updates", true);
    endpoint.refusal_fallback = config.get_bool("model.refusal_fallback", true);
    Ok(Arc::new(HttpProvider::new(endpoint)?))
}

/// Every provider clite-rust knows, with whether credentials are present.
pub fn list_providers(paths: &Paths, config: &Config) -> Vec<ProviderInfo> {
    let section = model_section(config);
    let owner = config_owner(paths, config, &section).map(|p| p.name);
    list_profiles(config)
        .into_iter()
        .map(|p| {
            let models = list_models(paths, config, &p.name);
            let default_model = if owner.as_deref() == Some(p.name.as_str()) && !section.default.is_empty() {
                section.default.clone()
            } else if !p.default_model.is_empty() {
                p.default_model.clone()
            } else {
                models.first().cloned().unwrap_or_default()
            };
            ProviderInfo {
                configured: p.is_configured(paths),
                name: p.name,
                display_name: p.display_name,
                models,
                default_model,
            }
        })
        .collect()
}

// ── model catalog ────────────────────────────────────────────────────────────────────────

fn cache_file(home: &std::path::Path, provider: &str) -> PathBuf {
    home.join("cache").join("models").join(format!("{provider}.json"))
}

/// `(id, context_length)` from the on-disk catalog cache (written by [`refresh_models`]).
fn cached_catalog(home: &std::path::Path, provider: &str) -> Option<Vec<(String, Option<u64>)>> {
    let text = std::fs::read_to_string(cache_file(home, provider)).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let models = data.get("models")?.as_array()?;
    Some(
        models
            .iter()
            .filter_map(|m| {
                let id = m.get("id")?.as_str()?.to_string();
                (!id.is_empty()).then(|| (id, m.get("context_length").and_then(Value::as_u64)))
            })
            .collect(),
    )
}

/// Rates the provider's cached live catalog reports for `model` (OpenRouter prices its list).
pub fn cached_model_pricing(home: &std::path::Path, provider: &str, model: &str) -> Option<ModelPricing> {
    let text = std::fs::read_to_string(cache_file(home, provider)).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    data.get("models")?
        .as_array()?
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(model))
        .and_then(|m| m.get("pricing")?.as_object().map(ModelPricing::from_map))
}

/// Models for `provider`: the cached live catalog when there is one, else the profile's list.
/// Never touches the network (call [`refresh_models`] for that).
pub fn list_models(paths: &Paths, config: &Config, provider: &str) -> Vec<String> {
    let Some(profile) = get_profile(provider, config) else { return Vec::new() };
    if let Some(cached) = cached_catalog(&paths.home, &profile.name).filter(|c| !c.is_empty()) {
        return cached.into_iter().map(|(id, _)| id).collect();
    }
    profile.fallback_models.clone()
}

const CONTEXT_KEYS: &[&str] =
    &["context_length", "context_window", "max_context_length", "max_input_tokens", "input_token_limit"];
/// Objects some catalogs nest the window in (Packet.ai: `{"hai": {"context_length": ..}}`).
const CONTEXT_PARENTS: &[&str] = &["hai"];

/// The context window one `/models` entry reports: a top-level key first, then the same keys
/// inside a known nested object. A number or a numeric string; zero counts as unknown.
fn entry_context_length(entry: &serde_json::Map<String, Value>) -> Option<u64> {
    let read = |m: &serde_json::Map<String, Value>| {
        CONTEXT_KEYS.iter().find_map(|k| {
            let v = m.get(*k)?;
            let n = v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
            (n >= 1.0).then_some(n as u64)
        })
    };
    read(entry).or_else(|| {
        CONTEXT_PARENTS.iter().find_map(|p| entry.get(*p).and_then(Value::as_object).and_then(read))
    })
}

/// Fetch the provider's live `/models` catalog, cache it on disk and return the ids.
pub async fn refresh_models(paths: &Paths, config: &Config, provider: &str) -> anyhow::Result<Vec<String>> {
    let profile =
        get_profile(provider, config).ok_or_else(|| anyhow::anyhow!("Unknown provider '{provider}'"))?;
    if !profile.supports_model_listing || profile.api_mode == API_MODE_MOCK {
        return Ok(list_models(paths, config, provider));
    }
    let section = model_section(config);
    let applies = config_owner(paths, config, &section).is_some_and(|o| o.name == profile.name);
    let base_url = if applies && !section.base_url.is_empty() {
        section.base_url.clone()
    } else {
        profile.resolve_base_url(paths)
    };
    let url = profile.listing_url(&base_url);
    let override_env = if applies { section.api_key_env.as_str() } else { "" };
    let api_key = credential(paths, &profile, &url, override_env).unwrap_or_default();
    let mut headers = profile.headers(&api_key);
    if profile.api_mode == API_MODE_ANTHROPIC {
        headers.push(("anthropic-version".into(), anthropic::ANTHROPIC_VERSION.into()));
    }
    let client = http::build_client(&url)?;
    let request = http::HttpRequest { url, headers, body: Value::Null };
    let payload = http::get_json(&client, &request, 10.0, &CancellationToken::new()).await?;
    let entries = payload
        .get("data")
        .or_else(|| payload.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut models = Vec::new();
    for entry in entries {
        let (id, ctx, name, pricing) = match &entry {
            Value::String(s) => (s.clone(), None, String::new(), None),
            Value::Object(m) => {
                let id = m.get("id").or_else(|| m.get("name")).and_then(Value::as_str).unwrap_or("");
                let ctx = entry_context_length(m);
                let name =
                    m.get("display_name").or_else(|| m.get("name")).and_then(Value::as_str).unwrap_or("");
                let pricing = m.get("pricing").and_then(Value::as_object).map(ModelPricing::from_map);
                (id.trim_start_matches("models/").to_string(), ctx, name.to_string(), pricing)
            }
            _ => continue,
        };
        if !id.is_empty() {
            let mut model = json!({"id": id, "context_length": ctx, "name": name});
            if let Some(p) = pricing {
                model["pricing"] = serde_json::to_value(p).unwrap_or(Value::Null);
            }
            models.push(model);
        }
    }
    if models.is_empty() {
        anyhow::bail!("the provider listed no models");
    }
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let data = json!({"fetched_at": fetched_at, "models": models});
    clite_core::io::atomic_write(&cache_file(&paths.home, &profile.name), data.to_string().as_bytes())?;
    Ok(models.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect())
}

/// The context window for `route`, in tokens: the config's explicit `model.context_length`
/// (when the config's model settings belong to this provider), else the profile's catalog,
/// else the cached live catalog, else a conservative default.
pub fn context_length(config: &Config, route: &Route) -> u64 {
    let section = model_section(config);
    let owns =
        section.provider.is_empty() || section.provider == "auto" || section.provider == route.provider;
    if owns && let Some(explicit) = config.get_u64("model.context_length").filter(|n| *n > 0) {
        return explicit.max(MIN_CONTEXT_LENGTH);
    }
    if let Some(n) = get_profile(&route.provider, config).and_then(|p| p.context_length(&route.model)) {
        return n;
    }
    if let Some(home) = config.path.as_ref().and_then(|p| p.parent())
        && let Some(n) = cached_catalog(home, &route.provider)
            .and_then(|c| c.into_iter().find(|(id, _)| id == &route.model).and_then(|(_, n)| n))
    {
        return n;
    }
    DEFAULT_CONTEXT_LENGTH
}

#[cfg(test)]
mod tests;
