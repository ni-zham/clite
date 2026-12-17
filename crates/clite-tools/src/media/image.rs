//! `image_generate` (port of `tools/image_gen.py`, `tools/builtin/image_gen.py` and the bundled
//! `image-gen-openai` plugin): draw a picture through the OpenAI Images API and save it under
//! the session's working directory, as Python does. The tool is offered only when a provider
//! has its key.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use clite_core::{Config, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use super::{SecretFn, client, failure, paths_for, slug};
use crate::util::{arg_int, arg_nonempty, error};

pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
pub const IMAGES_URL: &str = "https://api.openai.com/v1/images/generations";
pub const DEFAULT_MODEL: &str = "gpt-image-1";
/// Sizes the Images API documents for gpt-image-1.
pub const SUPPORTED_SIZES: &[&str] = &["1024x1024", "1536x1024", "1024x1536"];
pub const MAX_PROMPT_CHARS: usize = 4000;
pub const MAX_COUNT: i64 = 4;
pub const DEFAULT_OUTPUT_DIR: &str = "generated-images";
const USER_AGENT: &str = "clite (+image_generate; openai)";

/// One picture from a provider: its bytes and media type.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedImage {
    pub media_type: String,
    pub data: Vec<u8>,
    pub revised_prompt: Option<String>,
}

/// The `openai-images` provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageProvider {
    pub url: String,
    pub key: String,
    pub model: String,
}

/// The active provider (`image.provider` names `openai-images`, the only one), or `None` when
/// its key is missing.
pub fn image_provider(config: &Config, secret: SecretFn) -> Option<ImageProvider> {
    let key = secret(OPENAI_API_KEY_ENV).filter(|k| !k.trim().is_empty())?;
    let base = config.get_str("image.base_url");
    let url = if base.trim().is_empty() {
        IMAGES_URL.to_string()
    } else {
        base.trim().trim_end_matches('/').into()
    };
    let model = config.get_str("image.model");
    let model = if model.trim().is_empty() { DEFAULT_MODEL.to_string() } else { model.trim().to_string() };
    Some(ImageProvider { url, key, model })
}

pub fn image_provider_for(config: &Config, paths: &Paths) -> Option<ImageProvider> {
    let lookup = |k: &str| paths.secret(k);
    image_provider(config, &lookup)
}

impl ImageProvider {
    pub fn name(&self) -> &'static str {
        "openai-images"
    }

    pub async fn generate(
        &self,
        prompt: &str,
        size: &str,
        count: i64,
    ) -> Result<Vec<GeneratedImage>, String> {
        let mut payload = json!({"model": self.model, "prompt": prompt, "n": count});
        if !size.is_empty() {
            payload["size"] = json!(size);
        }
        let http = client(Duration::from_secs(120), USER_AGENT)?;
        let response = http
            .post(&self.url)
            .bearer_auth(&self.key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(failure(response).await);
        }
        let body: Value = response.json().await.map_err(|e| e.to_string())?;
        Ok(parse_images(&body))
    }
}

/// An Images API reply as images; entries without `b64_json` are skipped.
pub fn parse_images(body: &Value) -> Vec<GeneratedImage> {
    let Some(items) = body.get("data").and_then(Value::as_array) else { return Vec::new() };
    items
        .iter()
        .filter_map(|item| {
            let encoded = item.get("b64_json").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            let data = base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok()?;
            let media_type = item
                .get("output_format")
                .and_then(Value::as_str)
                .filter(|f| !f.is_empty())
                .map(|f| format!("image/{f}"))
                .unwrap_or_else(|| "image/png".into());
            let revised = item
                .get("revised_prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(GeneratedImage { media_type, data, revised_prompt: revised })
        })
        .collect()
}

fn extension(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => ".png",
    }
}

fn output_path(cwd: &std::path::Path, stem: &str, extension: &str, index: usize, count: usize) -> PathBuf {
    let stem = slug(stem, "image");
    let suffix = if count == 1 { String::new() } else { format!("-{}", index + 1) };
    cwd.join(DEFAULT_OUTPUT_DIR).join(format!("{stem}{suffix}{extension}"))
}

pub struct ImageGenerateTool;

#[async_trait]
impl Tool for ImageGenerateTool {
    fn name(&self) -> &str {
        "image_generate"
    }
    fn toolset(&self) -> &str {
        "vision"
    }
    fn description(&self) -> &str {
        "Create an image from a text description (and optionally edit an existing one) and save \
         it to a file. Returns the path(s) of the saved image(s). Use it when the user asks for a \
         picture, a diagram or an illustration."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "What the image should show."},
                "size": {
                    "type": "string",
                    "description": "Requested size as WIDTHxHEIGHT (e.g. 1024x1024); omit for the provider's default.",
                },
                "count": {"type": "integer", "description": format!("How many images to make (default 1, max {MAX_COUNT}).")},
                "output_name": {
                    "type": "string",
                    "description": "Base file name without extension; defaults to a slug of the prompt.",
                },
            },
            "required": ["prompt"],
        })
    }
    fn is_available(&self, config: &Config) -> bool {
        image_provider_for(config, &paths_for(config)).is_some()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let prompt = arg_nonempty(&args, "prompt").unwrap_or_default().trim().to_string();
        if prompt.is_empty() {
            return error("prompt is required; describe the image to make");
        }
        let length = prompt.chars().count();
        if length > MAX_PROMPT_CHARS {
            return error(format!("prompt is {length} characters; keep it under {MAX_PROMPT_CHARS}"));
        }
        let size = arg_nonempty(&args, "size").unwrap_or_default().trim().to_string();
        let count = match arg_int(&args, "count") {
            Ok(v) => v.unwrap_or(1).clamp(1, MAX_COUNT),
            Err(()) => return error("count must be an integer"),
        };
        let Some(provider) = image_provider_for(&ctx.config, &ctx.paths) else {
            return error(
                "no image generation provider is configured; set OPENAI_API_KEY in .env or set \
                 image.provider in config.yaml",
            );
        };
        if !size.is_empty() && !SUPPORTED_SIZES.contains(&size.as_str()) {
            return error(format!(
                "size '{size}' is not supported by {}; use one of: {}",
                provider.name(),
                SUPPORTED_SIZES.join(", ")
            ));
        }
        let images = match provider.generate(&prompt, &size, count).await {
            Ok(images) => images,
            Err(e) => return error(format!("image generation failed: {}", crate::guard::redact(&e))),
        };
        if images.is_empty() {
            return error("the provider returned no images; try a different prompt");
        }
        let stem = arg_nonempty(&args, "output_name")
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| slug(&prompt, "image"));
        let total = images.len();
        let mut saved = Vec::new();
        for (index, image) in images.iter().take(count as usize).enumerate() {
            let target = output_path(&ctx.cwd, &stem, extension(&image.media_type), index, total);
            let decision = crate::guard::check_file_write(&target, ctx).await;
            if !decision.approved {
                return error(crate::guard::refusal("write", &target, &decision.reason));
            }
            if let Some(parent) = target.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return error(format!("could not write {}: {e}", target.display()));
            }
            if let Err(e) = std::fs::write(&target, &image.data) {
                return error(format!("could not write {}: {e}", target.display()));
            }
            let mut entry = json!({
                "path": target.display().to_string(),
                "media_type": image.media_type,
                "bytes": image.data.len(),
            });
            if let Some(revised) = &image.revised_prompt {
                entry["revised_prompt"] = json!(revised);
            }
            saved.push(entry);
        }
        json!({"provider": provider.name(), "images": saved}).to_string()
    }
}
