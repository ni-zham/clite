//! Model pricing and cost estimation (mirrors `clite/providers/pricing.py`).
//!
//! Rates are USD per million tokens in four dimensions: input (prompt tokens not served from or
//! written to the cache), output (reasoning included), cache read and cache write.
//!
//! Resolution, first hit wins:
//! 1. the user's overrides in config (`pricing.overrides`, or `model.pricing`), by exact model id,
//!    `provider:model`, then longest prefix;
//! 2. the provider profile's table (exact id, then longest prefix);
//! 3. the cached live catalog, when the provider reports prices (OpenRouter);
//! 4. none: the model is unpriced and its cost unknown (never guessed as zero).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use clite_core::{Config, Paths, Usage};

use crate::registry::get_profile;

/// Rates in USD per million tokens.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_cost_per_million: f64,
    pub output_cost_per_million: f64,
    pub cache_read_cost_per_million: f64,
    pub cache_write_cost_per_million: f64,
    /// A request whose prompt (input plus cache reads and writes) is over this many tokens pays
    /// the `long_prompt` rates on all of its tokens. Unset: one price at every length.
    #[serde(default)]
    pub long_prompt_threshold: Option<u64>,
    #[serde(default)]
    pub long_prompt: Option<Box<ModelPricing>>,
}

impl ModelPricing {
    pub const fn new(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Self {
        ModelPricing {
            input_cost_per_million: input,
            output_cost_per_million: output,
            cache_read_cost_per_million: cache_read,
            cache_write_cost_per_million: cache_write,
            long_prompt_threshold: None,
            long_prompt: None,
        }
    }

    pub fn with_long_prompt(mut self, threshold: u64, rates: ModelPricing) -> Self {
        self.long_prompt_threshold = Some(threshold);
        self.long_prompt = Some(Box::new(rates));
        self
    }

    /// The USD cost of one request's tokens.
    pub fn calculate_cost(&self, usage: &Usage) -> f64 {
        if let (Some(long), Some(threshold)) = (&self.long_prompt, self.long_prompt_threshold)
            && usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens > threshold
        {
            return long.calculate_cost(usage);
        }
        let m = |tokens: u64, rate: f64| tokens as f64 / 1_000_000.0 * rate;
        m(usage.input_tokens, self.input_cost_per_million)
            + m(usage.output_tokens, self.output_cost_per_million)
            + m(usage.cache_read_tokens, self.cache_read_cost_per_million)
            + m(usage.cache_write_tokens, self.cache_write_cost_per_million)
    }

    /// Rates from the many shapes they come in: our own field names, the short config keys
    /// (`input`, `output`, `cache_read`, `cache_write`), or a catalog's per-token prices
    /// (OpenRouter's `prompt`, `completion`, `input_cache_read`, `input_cache_write`, as strings).
    pub fn from_map(data: &Map<String, Value>) -> Self {
        let first = |keys: &[&str]| -> f64 {
            keys.iter().find(|k| data.contains_key(**k)).map(|k| to_million_rate(&data[*k])).unwrap_or(0.0)
        };
        let mut pricing = ModelPricing::new(
            first(&["input_cost_per_million", "input", "prompt_cost_per_million", "prompt"]),
            first(&["output_cost_per_million", "output", "completion_cost_per_million", "completion"]),
            first(&["cache_read_cost_per_million", "cache_read", "input_cache_read", "cache_read_token"]),
            first(&["cache_write_cost_per_million", "cache_write", "input_cache_write", "cache_write_token"]),
        );
        // Our own serialised form (the catalog cache) keeps the long-prompt tier.
        if let (Some(threshold), Some(Value::Object(long))) =
            (data.get("long_prompt_threshold").and_then(Value::as_u64), data.get("long_prompt"))
        {
            pricing = pricing.with_long_prompt(threshold, ModelPricing::from_map(long));
        }
        pricing
    }
}

/// A rate as USD per million tokens. Values below 0.0001 are per-token rates (catalogs such as
/// OpenRouter report 0.000003) and are scaled up. Junk is zero, as in Python.
fn to_million_rate(value: &Value) -> f64 {
    let rate = match value {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if !rate.is_finite() {
        return 0.0;
    }
    if rate > 0.0 && rate < 0.0001 { rate * 1_000_000.0 } else { rate }
}

/// Exact `model` or `provider:model` first, then the longest prefix of either.
fn match_override<'a>(
    model: &str,
    provider: &str,
    overrides: &'a Map<String, Value>,
) -> Option<&'a Map<String, Value>> {
    let mut candidates = vec![model.to_string()];
    if !provider.is_empty() {
        candidates.push(format!("{provider}:{model}"));
    }
    for c in &candidates {
        if let Some(Value::Object(entry)) = overrides.get(c) {
            return Some(entry);
        }
    }
    overrides
        .iter()
        .filter_map(|(pattern, v)| match v {
            Value::Object(entry) if candidates.iter().any(|c| c.starts_with(pattern.as_str())) => {
                Some((pattern, entry))
            }
            _ => None,
        })
        .max_by_key(|(pattern, _)| pattern.len())
        .map(|(_, entry)| entry)
}

fn overrides(config: &Config) -> Option<Map<String, Value>> {
    for key in ["pricing.overrides", "model.pricing"] {
        if let Some(Value::Object(map)) = config.get_json(key)
            && !map.is_empty()
        {
            return Some(map);
        }
    }
    None
}

/// The rates for `model` on `provider`, or None when nothing prices it.
pub fn resolve_model_pricing(
    paths: &Paths,
    config: &Config,
    provider: &str,
    model: &str,
) -> Option<ModelPricing> {
    if model.is_empty() {
        return None;
    }
    if let Some(map) = overrides(config)
        && let Some(entry) = match_override(model, provider, &map)
    {
        return Some(ModelPricing::from_map(entry));
    }
    let profile = get_profile(provider, config);
    if let Some(declared) = profile.as_ref().and_then(|p| p.model_pricing(model)) {
        return Some(declared);
    }
    let name = profile.map(|p| p.name).unwrap_or_else(|| provider.to_string());
    if name.is_empty() {
        return None;
    }
    crate::cached_model_pricing(&paths.home, &name, model)
}

/// The estimated cost of one call, or None when the model is unpriced.
pub fn estimate_cost(
    paths: &Paths,
    config: &Config,
    provider: &str,
    model: &str,
    usage: &Usage,
) -> Option<f64> {
    resolve_model_pricing(paths, config, provider, model).map(|p| p.calculate_cost(usage))
}

/// `$0.0123`, or `unknown`.
pub fn format_cost(cost: Option<f64>) -> String {
    match cost {
        Some(c) => format!("${c:.4}"),
        None => "unknown".to_string(),
    }
}

// ── the bundled tables ───────────────────────────────────────────────────────────────────

/// Anthropic, checked against the published price list on 2026-10-29: (input, output,
/// cache read, cache write at the 5-minute rate). A model of a line not listed yet is priced
/// like the line's newest.
pub(crate) fn anthropic_table() -> Vec<(String, ModelPricing)> {
    let fable_5_1 = ModelPricing::new(10.0, 50.0, 0.25, 12.50);
    let opus_5_5 = ModelPricing::new(4.0, 20.0, 0.20, 5.00);
    let sonnet_5_5 = ModelPricing::new(2.0, 10.0, 0.10, 2.50);
    let haiku_5_5 = ModelPricing::new(0.10, 0.50, 0.01, 0.125)
        .with_long_prompt(100_000, ModelPricing::new(0.50, 2.50, 0.05, 0.625));
    let opus_4_5 = ModelPricing::new(5.0, 25.0, 0.50, 6.25);
    let sonnet_4 = ModelPricing::new(3.0, 15.0, 0.30, 3.75);
    let opus_4 = ModelPricing::new(15.0, 75.0, 1.50, 18.75);
    let fable_5 = ModelPricing::new(10.0, 50.0, 1.00, 12.50);
    [
        ("claude-fable-5-1", fable_5_1.clone()),
        ("claude-fable-5", fable_5.clone()),
        ("claude-mythos-5-1", fable_5_1.clone()),
        ("claude-mythos-5", fable_5),
        ("claude-opus-5-5", opus_5_5.clone()),
        ("claude-opus-5", opus_4_5.clone()),
        ("claude-opus-4-8", opus_4_5.clone()),
        ("claude-opus-4-7", opus_4_5.clone()),
        ("claude-opus-4-6", opus_4_5.clone()),
        ("claude-opus-4-5", opus_4_5),
        ("claude-opus-4-", opus_4.clone()),
        ("claude-sonnet-5-5", sonnet_5_5.clone()),
        ("claude-sonnet-5", ModelPricing::new(2.0, 10.0, 0.20, 2.50)),
        ("claude-sonnet-4-", sonnet_4.clone()),
        ("claude-haiku-5-5", haiku_5_5.clone()),
        ("claude-haiku-4-5", ModelPricing::new(1.0, 5.0, 0.10, 1.25)),
        ("claude-3-7-sonnet", sonnet_4.clone()),
        ("claude-3-5-sonnet", sonnet_4),
        ("claude-3-5-haiku", ModelPricing::new(0.80, 4.0, 0.08, 1.00)),
        ("claude-3-opus", opus_4),
        ("claude-3-haiku", ModelPricing::new(0.25, 1.25, 0.03, 0.30)),
        ("claude-fable-", fable_5_1.clone()),
        ("claude-opus-", opus_5_5),
        ("claude-sonnet-", sonnet_5_5),
        ("claude-haiku-", haiku_5_5),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn usage(input: u64, output: u64, read: u64, write: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: read,
            cache_write_tokens: write,
            reasoning_tokens: 0,
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn cost_and_the_long_prompt_tier() {
        let p = ModelPricing::new(3.0, 15.0, 0.30, 3.75);
        assert!(close(p.calculate_cost(&usage(1_000_000, 1_000_000, 1_000_000, 1_000_000)), 22.05));
        assert!(close(p.calculate_cost(&usage(1000, 500, 0, 0)), 0.0105));
        let haiku = anthropic_table().into_iter().find(|(k, _)| k == "claude-haiku-5-5").unwrap().1;
        // At the threshold: the base rates. Over it (cache reads count): five times them, on all tokens.
        assert!(close(haiku.calculate_cost(&usage(100_000, 0, 0, 0)), 0.01));
        assert!(close(haiku.calculate_cost(&usage(60_000, 1_000, 40_001, 0)), 0.03 + 0.0025 + 0.00200005));
    }

    #[test]
    fn rates_from_every_shape() {
        let m = |v: Value| ModelPricing::from_map(v.as_object().unwrap());
        assert_eq!(
            m(json!({"input": 1, "output": 2, "cache_read": 0.1, "cache_write": 1.25})),
            ModelPricing::new(1.0, 2.0, 0.1, 1.25)
        );
        // OpenRouter: per-token strings.
        let or = m(
            json!({"prompt": "0.000003", "completion": "0.000015", "input_cache_read": "0.0000003", "request": "0"}),
        );
        assert!(close(or.input_cost_per_million, 3.0) && close(or.output_cost_per_million, 15.0));
        assert!(close(or.cache_read_cost_per_million, 0.3) && or.cache_write_cost_per_million == 0.0);
        // A present key wins even when another spelling follows.
        assert_eq!(m(json!({"input_cost_per_million": 2, "input": 9})).input_cost_per_million, 2.0);
        assert_eq!(m(json!({"input": "junk"})).input_cost_per_million, 0.0);
        // Our own serialised form round-trips, long-prompt tier included.
        let haiku = anthropic_table().into_iter().find(|(k, _)| k == "claude-haiku-5-5").unwrap().1;
        assert_eq!(m(serde_json::to_value(&haiku).unwrap()), haiku);
    }

    #[test]
    fn layered_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let plain = Config::default();
        let anth = |m: &str| resolve_model_pricing(&paths, &plain, "anthropic", m);
        assert_eq!(anth("claude-opus-4-1-20250805").unwrap().input_cost_per_million, 15.0);
        assert_eq!(anth("claude-opus-4-6").unwrap().input_cost_per_million, 5.0);
        assert_eq!(anth("claude-opus-5-5").unwrap().input_cost_per_million, 4.0);
        assert_eq!(anth("claude-opus-7").unwrap().input_cost_per_million, 4.0); // newest of the line
        assert_eq!(
            resolve_model_pricing(&paths, &plain, "claude", "claude-sonnet-4-5")
                .unwrap()
                .input_cost_per_million,
            3.0
        );
        assert!(anth("gpt-5").is_none());
        assert!(resolve_model_pricing(&paths, &plain, "openai", "gpt-5").is_none());
        assert!(resolve_model_pricing(&paths, &plain, "anthropic", "").is_none());

        let config = Config::from_yaml(
            "pricing:\n  overrides:\n    gpt-5: {input: 1.25, output: 10}\n    'openai:gpt-5-mini': {input: 0.25, output: 2}\n    'claude-': {input: 1, output: 1}\n    'claude-opus-': {input: 2, output: 2}\n",
        )
        .unwrap();
        let r =
            |p: &str, m: &str| resolve_model_pricing(&paths, &config, p, m).map(|x| x.input_cost_per_million);
        assert_eq!(r("openai", "gpt-5"), Some(1.25));
        assert_eq!(r("openai", "gpt-5-mini"), Some(0.25)); // provider:model, exact
        assert_eq!(r("azure", "gpt-5-mini"), Some(1.25)); // prefix "gpt-5"
        assert_eq!(r("anthropic", "claude-opus-5-5"), Some(2.0)); // longest prefix beats the profile
        let short = Config::from_yaml("model:\n  pricing:\n    my-model: {input: 7}\n").unwrap();
        assert_eq!(
            resolve_model_pricing(&paths, &short, "custom", "my-model").unwrap().input_cost_per_million,
            7.0
        );
        assert_eq!(format_cost(Some(0.01234)), "$0.0123");
        assert_eq!(format_cost(None), "unknown");
    }
}
