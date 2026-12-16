//! Embeddings: text into unit vectors for memory search (port of
//! `clite/providers/embeddings.py`).
//!
//! Two kinds of embedder, used side by side and never mixed:
//!
//! * [`HashingEmbedder`], built in: offline and deterministic. It hashes words, light stems
//!   (Indonesian and English affixes) and character trigrams into a small vector, so it matches
//!   typos and word forms ("dikonfigurasikan" ~ "konfigurasi"), but not synonyms.
//! * [`ProviderEmbedder`], a provider's OpenAI-style `POST {base_url}/embeddings` (an API, or a
//!   local server such as Ollama, vLLM or LM Studio).
//!
//! Every vector belongs to a *space* (kind, model and size); vectors from two spaces are
//! never compared. Sending text to a provider is opt-in (`embeddings.provider`), and the
//! caller hands the provider embedder its credential redactor ([`ProviderEmbedder::with_redactor`])
//! so pasted secrets never leave the machine.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use clite_core::{CancellationToken, Config, Paths};

use crate::registry::{Profile, Signing, get_profile};

pub type Vector = Vec<f64>;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct EmbeddingError(pub String);

fn fail<T>(message: impl Into<String>) -> Result<T, EmbeddingError> {
    Err(EmbeddingError(message.into()))
}

// ── vector helpers ───────────────────────────────────────────────────────────────────────

pub fn normalize(vector: &[f64]) -> Vector {
    let norm = vector.iter().map(|v| v * v).sum::<f64>().sqrt();
    if norm == 0.0 { vec![0.0; vector.len()] } else { vector.iter().map(|v| v / norm).collect() }
}

/// Cosine of two unit vectors (their dot product).
pub fn cosine(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// A unit vector as int8 bytes (a quarter of float32), for storing on disk.
pub fn quantize(vector: &[f64]) -> Vec<u8> {
    vector.iter().map(|v| ((v * 127.0).round_ties_even().clamp(-127.0, 127.0) as i8) as u8).collect()
}

pub fn dequantize(blob: &[u8]) -> Vector {
    normalize(&blob.iter().map(|b| f64::from(*b as i8) / 127.0).collect::<Vec<_>>())
}

/// Approximate cosine of two quantized unit vectors, without decoding them.
pub fn cosine_quantized(a: &[u8], b: &[u8]) -> f64 {
    let dot: i64 = a.iter().zip(b).map(|(x, y)| i64::from(*x as i8) * i64::from(*y as i8)).sum();
    dot as f64 / (127.0 * 127.0)
}

/// Merge best-first rankings from different retrievers by rank alone (a BM25 score and a
/// cosine are not on one scale). `k` damps the weight of the top ranks; Python uses 60.
pub fn reciprocal_rank_fusion<K: Clone + Eq + std::hash::Hash>(
    rankings: &[Vec<K>],
    k: usize,
) -> Vec<(K, f64)> {
    let mut order: Vec<K> = Vec::new();
    let mut scores: HashMap<K, f64> = HashMap::new();
    for ranking in rankings {
        for (rank, key) in ranking.iter().enumerate() {
            let entry = scores.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                0.0
            });
            *entry += 1.0 / (k + rank + 1) as f64;
        }
    }
    let mut merged: Vec<(K, f64)> = order.into_iter().map(|key| (key.clone(), scores[&key])).collect();
    merged.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable: ties keep first-seen order
    merged
}

// ── the built-in embedder ────────────────────────────────────────────────────────────────

const PREFIXES: &[&str] = &[
    "memper", "diper", "meng", "meny", "peng", "peny", "mem", "men", "pem", "pen", "ber", "ter", "per", "me",
    "di", "ke", "se", "pe", "un", "re",
];
const SUFFIXES: &[&str] = &[
    "kannya", "annya", "ation", "ments", "ings", "kan", "nya", "ing", "ion", "ment", "an", "ed", "es", "i",
    "s",
];

/// A crude Indonesian/English stem (one common suffix, then one prefix, stripped while at
/// least four characters remain); an extra feature beside the word, never a replacement.
pub fn stem(word: &str) -> String {
    let mut stem = word.to_string();
    let chars = |s: &str| s.chars().count();
    if let Some(suffix) = SUFFIXES.iter().find(|s| chars(&stem) >= chars(s) + 4 && stem.ends_with(*s)) {
        stem.truncate(stem.len() - suffix.len());
    }
    if let Some(prefix) = PREFIXES.iter().find(|p| chars(&stem) >= chars(p) + 4 && stem.starts_with(*p)) {
        stem.drain(..prefix.len());
    }
    stem
}

/// CRC-32 (IEEE), as `zlib.crc32`, so hashed features land where Python puts them.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Feature hashing of words, stems and character trigrams. Each feature is hashed (CRC-32,
/// stable everywhere) to one dimension and a sign; counts are dampened with `1 + ln`.
#[derive(Debug, Clone)]
pub struct HashingEmbedder {
    pub dimensions: usize,
    pub space: String,
}

impl HashingEmbedder {
    pub const VERSION: u32 = 1;

    pub fn new(dimensions: usize) -> Self {
        let dimensions = dimensions.max(32);
        HashingEmbedder { dimensions, space: format!("hash-v{}:{dimensions}", Self::VERSION) }
    }

    fn features(text: &str) -> Vec<(String, f64)> {
        let mut features: Vec<(String, f64)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut add = |name: String, weight: f64| match index.get(&name) {
            Some(&i) => features[i].1 += weight,
            None => {
                index.insert(name.clone(), features.len());
                features.push((name, weight));
            }
        };
        let lowered = text.to_lowercase();
        for raw in lowered.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
            add(format!("w:{raw}"), 1.0);
            let root = stem(raw);
            if root != raw {
                add(format!("s:{root}"), 0.8);
            }
            let padded: Vec<char> = format!("<{root}>").chars().collect();
            for gram in padded.windows(3) {
                add(format!("c:{}", gram.iter().collect::<String>()), 0.35);
            }
        }
        features
    }

    pub fn embed(&self, text: &str) -> Vector {
        let mut vector = vec![0.0; self.dimensions];
        for (name, weight) in Self::features(text) {
            let digest = crc32(name.as_bytes());
            let sign = if digest & 0x8000_0000 != 0 { 1.0 } else { -1.0 };
            vector[digest as usize % self.dimensions] +=
                if weight >= 1.0 { sign * (1.0 + weight.ln()) } else { sign * weight };
        }
        normalize(&vector)
    }

    pub fn embed_documents(&self, texts: &[String]) -> Vec<Vector> {
        texts.iter().map(|t| self.embed(t)).collect()
    }

    pub fn embed_query(&self, text: &str) -> Vector {
        self.embed(text)
    }
}

// ── provider embedders ───────────────────────────────────────────────────────────────────

/// The `embeddings:` section of config.yaml.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingSettings {
    pub provider: String,
    pub model: String,
    pub dimensions: usize,
    pub base_url: String,
    pub api_key_env: String,
    pub timeout_secs: f64,
    pub hash_dimensions: usize,
}

impl EmbeddingSettings {
    pub fn from_config(config: &Config) -> Self {
        let positive = |key: &str, default: f64| config.get_f64(key).filter(|v| *v > 0.0).unwrap_or(default);
        EmbeddingSettings {
            provider: config.get_str("embeddings.provider").trim().to_string(),
            model: config.get_str("embeddings.model").trim().to_string(),
            dimensions: config.get_u64("embeddings.dimensions").unwrap_or(0) as usize,
            base_url: config.get_str("embeddings.base_url").trim().trim_end_matches('/').to_string(),
            api_key_env: config.get_str("embeddings.api_key_env").trim().to_string(),
            timeout_secs: positive("embeddings.timeout_seconds", 30.0),
            hash_dimensions: positive("embeddings.hash_dimensions", 256.0) as usize,
        }
    }
}

pub type Redactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// A provider's OpenAI-style `POST {base_url}/embeddings`.
pub struct ProviderEmbedder {
    pub settings: EmbeddingSettings,
    pub profile: Profile,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    /// The size of the vectors seen so far (or asked for).
    pub dimensions: usize,
    pub space: String,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
    redactor: Option<Redactor>,
}

impl std::fmt::Debug for ProviderEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderEmbedder")
            .field("space", &self.space)
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl ProviderEmbedder {
    /// Set up from settings; makes no network call. A vendor key only goes to the vendor's
    /// own endpoint: another endpoint needs `embeddings.api_key_env`.
    pub fn new(paths: &Paths, config: &Config, settings: EmbeddingSettings) -> Result<Self, EmbeddingError> {
        let Some(profile) = get_profile(&settings.provider, config) else {
            return fail(format!("unknown embeddings provider '{}'", settings.provider));
        };
        if profile.signing != Signing::None || profile.api_mode != crate::API_MODE_CHAT_COMPLETIONS {
            return fail(format!("{} has no OpenAI-style /embeddings route here", profile.display_name));
        }
        let model = if settings.model.is_empty() {
            profile.default_embedding_model.clone()
        } else {
            settings.model.clone()
        };
        if model.is_empty() {
            return fail(format!(
                "provider '{}' has no known embedding model; set embeddings.model",
                settings.provider
            ));
        }
        let base_url = if settings.base_url.is_empty() {
            profile.resolve_base_url(paths).trim_end_matches('/').to_string()
        } else {
            settings.base_url.clone()
        };
        if base_url.is_empty() {
            return fail(format!("provider '{}' has no base URL; set embeddings.base_url", profile.name));
        }
        let key = if !settings.api_key_env.is_empty() {
            match paths.secret(&settings.api_key_env) {
                Some(k) => k.trim().to_string(),
                None => {
                    return fail(format!(
                        "embeddings.api_key_env names {}, which is not set",
                        settings.api_key_env
                    ));
                }
            }
        } else {
            crate::credential(paths, &profile, &base_url, "").map_err(EmbeddingError)?
        };
        let client = crate::http::build_client(&base_url).map_err(|e| EmbeddingError(e.to_string()))?;
        let dims =
            if settings.dimensions > 0 { settings.dimensions.to_string() } else { "native".to_string() };
        Ok(ProviderEmbedder {
            space: format!("{}:{model}:{dims}", profile.name),
            provider: profile.name.clone(),
            headers: profile.headers(&key),
            dimensions: settings.dimensions,
            model,
            base_url,
            profile,
            settings,
            client,
            redactor: None,
        })
    }

    /// Run every input through `redact` before it leaves the machine.
    pub fn with_redactor(mut self, redact: Redactor) -> Self {
        self.redactor = Some(redact);
        self
    }

    async fn post(
        &mut self,
        inputs: Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vector>, EmbeddingError> {
        let mut body = json!({"model": self.model, "input": inputs});
        let param = &self.profile.embedding_dimensions_param;
        if self.settings.dimensions > 0 && !param.is_empty() {
            body[param.as_str()] = json!(self.settings.dimensions);
        }
        let request = crate::http::HttpRequest {
            url: format!("{}/embeddings", self.base_url),
            headers: self.headers.clone(),
            body,
        };
        let response = crate::http::post_json(&self.client, &request, self.settings.timeout_secs, cancel)
            .await
            .map_err(|e| EmbeddingError(format!("embedding request to {} failed: {e}", self.provider)))?;
        let rows = response.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
        if rows.len() != inputs.len() {
            return fail(format!(
                "{} returned {} vectors for {} inputs",
                self.provider,
                rows.len(),
                inputs.len()
            ));
        }
        let mut rows: Vec<(i64, Value)> =
            rows.into_iter().map(|r| (r.get("index").and_then(Value::as_i64).unwrap_or(0), r)).collect();
        rows.sort_by_key(|(i, _)| *i);
        let mut vectors = Vec::with_capacity(rows.len());
        for (_, row) in rows {
            let values: Option<Vec<f64>> = row
                .get("embedding")
                .and_then(Value::as_array)
                .filter(|v| !v.is_empty())
                .and_then(|v| v.iter().map(Value::as_f64).collect());
            let Some(values) = values else {
                return fail(format!("{} returned an empty or non-numeric embedding", self.provider));
            };
            vectors.push(normalize(&values));
        }
        let size = vectors[0].len();
        if vectors.iter().any(|v| v.len() != size) {
            return fail("vectors of different sizes in one response");
        }
        if self.dimensions > 0 && size != self.dimensions {
            return fail(format!(
                "asked for {} dimensions, got {size}; this model may not support resizing",
                self.dimensions
            ));
        }
        self.dimensions = size;
        Ok(vectors)
    }

    pub async fn embed_documents(
        &mut self,
        texts: &[String],
        cancel: &CancellationToken,
    ) -> Result<Vec<Vector>, EmbeddingError> {
        let cleaned: Vec<String> = texts
            .iter()
            .map(|t| {
                let t = match &self.redactor {
                    Some(redact) => redact(t),
                    None => t.clone(),
                };
                if t.is_empty() { " ".to_string() } else { t }
            })
            .collect();
        let mut vectors = Vec::with_capacity(cleaned.len());
        for chunk in cleaned.chunks(self.profile.embedding_batch_size.max(1)) {
            vectors.extend(self.post(chunk.to_vec(), cancel).await?);
        }
        Ok(vectors)
    }

    pub async fn embed_query(
        &mut self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<Vector, EmbeddingError> {
        let prefixed = format!("{}{text}", self.profile.embedding_query_prefix(&self.model));
        let mut vectors = self.embed_documents(&[prefixed], cancel).await?;
        Ok(vectors.remove(0))
    }
}

/// The built-in embedder, sized from config.
pub fn hashing_embedder(config: &Config) -> HashingEmbedder {
    HashingEmbedder::new(EmbeddingSettings::from_config(config).hash_dimensions)
}

/// The configured provider embedder, or `None` when none is configured or it cannot be set
/// up (unknown provider, missing key): search then uses the built-in space alone.
pub fn provider_embedder(paths: &Paths, config: &Config) -> Option<ProviderEmbedder> {
    let settings = EmbeddingSettings::from_config(config);
    if settings.provider.is_empty() {
        return None;
    }
    let provider = settings.provider.clone();
    ProviderEmbedder::new(paths, config, settings)
        .inspect_err(|e| tracing::warn!("embedding provider '{provider}' unavailable: {e}"))
        .ok()
}

#[cfg(test)]
#[path = "embeddings_tests.rs"]
mod tests;
