//! Everything a transport needs to shape one request for a resolved route.

use crate::registry::Profile;

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub provider: String,
    /// The route's model, used when a request names none.
    pub model: String,
    pub base_url: String,
    pub api_mode: String,
    pub profile: Profile,
    pub api_key: String,
    /// `model.max_tokens` from config, when the config's model settings belong to this route.
    pub config_max_tokens: Option<u64>,
    /// `prompt_caching.cache_ttl`: "5m" or "1h".
    pub cache_ttl: String,
    /// `display.progress_updates` (Anthropic's notes between tool calls).
    pub progress_updates: bool,
    /// `model.refusal_fallback` (Anthropic server-side fallback on a declined request).
    pub refusal_fallback: bool,
    /// Set when `api_key` is an OAuth access token from `<home>/auth.json`: it is checked, and
    /// refreshed when about to expire, before every request.
    pub oauth_home: Option<std::path::PathBuf>,
    /// Where a service-account assertion is traded (Vertex); Google's token endpoint when unset.
    /// Only tests point it elsewhere.
    pub token_url: Option<String>,
}

impl Endpoint {
    /// An endpoint for tests and simple uses: defaults for every knob.
    pub fn new(profile: Profile, model: &str, base_url: &str, api_key: &str) -> Self {
        Endpoint {
            provider: profile.name.clone(),
            model: model.to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_mode: profile.api_mode.clone(),
            profile,
            api_key: api_key.to_string(),
            config_max_tokens: None,
            cache_ttl: "5m".to_string(),
            progress_updates: true,
            refusal_fallback: true,
            oauth_home: None,
            token_url: None,
        }
    }
}
