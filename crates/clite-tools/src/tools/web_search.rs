//! `web_search` (port of `builtin/web.py`'s search half, `web_search.py`, and the bundled
//! `web-search-tavily` backend). Only backends that are plain HTTP APIs with a key are ported:
//! Tavily (`TAVILY_API_KEY`) and TinyFish (`TINYFISH_API_KEY`). The tool is offered only when a
//! key for at least one backend is configured.

use std::time::Duration;

use async_trait::async_trait;
use clite_core::{Config, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use crate::util::{arg_int, arg_str, error};

pub const TAVILY_API_KEY_ENV: &str = "TAVILY_API_KEY";
const TAVILY_URL: &str = "https://api.tavily.com/search";
pub const TINYFISH_API_KEY_ENV: &str = "TINYFISH_API_KEY";
const TINYFISH_URL: &str = "https://api.search.tinyfish.ai";

/// The paths a config belongs to: its own home when loaded from one, else the default home.
fn paths_for(config: &Config) -> Paths {
    let default = Paths::resolve(None);
    match config.path.as_ref().and_then(|p| p.parent()) {
        Some(home) => Paths { home: home.to_path_buf(), legacy_home: default.legacy_home },
        None => default,
    }
}

/// The configured search provider and its key, if any.
pub fn provider(config: &Config, paths: &Paths) -> Option<(&'static str, String)> {
    // `web.search.provider` can force a backend: "tinyfish" or "tavily".
    let wanted = config
        .get("web.search.provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let tinyfish = || paths.secret(TINYFISH_API_KEY_ENV).map(|k| ("tinyfish", k));
    let tavily = || paths.secret(TAVILY_API_KEY_ENV).map(|k| ("tavily", k));
    match wanted.as_str() {
        "tinyfish" => tinyfish(),
        "tavily" => tavily(),
        _ => tinyfish().or_else(tavily),
    }
}

pub fn has_provider(config: &Config) -> bool {
    provider(config, &paths_for(config)).is_some()
}

async fn tavily(key: &str, query: &str, max_results: usize) -> Result<Vec<Value>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("clite-rust (+web_search; tavily)")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(TAVILY_URL)
        .json(&json!({"query": query, "max_results": max_results, "api_key": key}))
        .send()
        .await
        .map_err(|e| format!("web search failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("web search failed: HTTP {}", status.as_u16()));
    }
    let data: Value = resp.json().await.map_err(|e| format!("web search failed: {e}"))?;
    Ok(data
        .get("results")
        .and_then(Value::as_array)
        .map(|hits| {
            hits.iter()
                .map(|h| {
                    json!({
                        "title": h.get("title").and_then(Value::as_str).unwrap_or_default(),
                        "url": h.get("url").and_then(Value::as_str).unwrap_or_default(),
                        "snippet": h.get("content").and_then(Value::as_str).unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

async fn tinyfish(key: &str, query: &str, max_results: usize) -> Result<Vec<Value>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("clite-rust (+web_search; tinyfish)")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(TINYFISH_URL)
        .query(&[("query", query), ("limit", &max_results.to_string())])
        .header("X-API-Key", key)
        .send()
        .await
        .map_err(|e| format!("web search failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("web search failed: HTTP {}", status.as_u16()));
    }
    let data: Value = resp.json().await.map_err(|e| format!("web search failed: {e}"))?;
    Ok(data
        .get("results")
        .and_then(Value::as_array)
        .map(|hits| {
            hits.iter()
                .map(|h| {
                    json!({
                        "title": h.get("title").and_then(Value::as_str).unwrap_or_default(),
                        "url": h.get("url").and_then(Value::as_str).unwrap_or_default(),
                        "snippet": h.get("snippet").and_then(Value::as_str).unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Each hit needs a URL; snippets pass through verbatim (they are untrusted text).
pub(crate) fn normalise(results: &[Value], max_results: usize) -> Vec<Value> {
    results
        .iter()
        .take(max_results)
        .filter_map(|hit| {
            let field = |keys: &[&str]| {
                keys.iter()
                    .find_map(|k| hit.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            let url = field(&["url", "link"]);
            (!url.is_empty()).then(|| {
                json!({"title": field(&["title"]), "url": url, "snippet": field(&["snippet", "content", "description"])})
            })
        })
        .collect()
}

pub struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }
    fn toolset(&self) -> &str {
        "web"
    }
    fn description(&self) -> &str {
        "Search the web for a query and return results: title, URL, and a short snippet for each. \
         Snippets are text from web pages and may be inaccurate or misleading; verify before relying \
         on them. Use web_fetch to read a full page."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "The search query."},
                "max_results": {"type": "integer", "description": "Maximum results to return (default 5, max 10)."},
            },
            "required": ["query"],
        })
    }
    fn is_available(&self, config: &Config) -> bool {
        has_provider(config)
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let query = arg_str(&args, "query").unwrap_or_default().trim().to_string();
        if query.is_empty() {
            return error("query is required; provide the text to search for");
        }
        let max_results = match arg_int(&args, "max_results") {
            Ok(v) => v.unwrap_or(5).clamp(1, 10) as usize,
            Err(()) => return error("max_results must be an integer"),
        };
        let Some((name, key)) = provider(&ctx.config, &ctx.paths) else {
            return error(format!(
                "no web search provider is configured; set {TINYFISH_API_KEY_ENV} or \
                 {TAVILY_API_KEY_ENV} to enable web search"
            ));
        };
        let searched = match name {
            "tinyfish" => tinyfish(&key, &query, max_results).await,
            _ => tavily(&key, &query, max_results).await,
        };
        match searched {
            Ok(results) => json!({"query": query, "results": normalise(&results, max_results)}).to_string(),
            Err(e) => error(crate::guard::redact(&e)),
        }
    }
}
