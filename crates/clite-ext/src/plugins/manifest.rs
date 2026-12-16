//! `plugin.yaml`: what a plugin says about itself before anything of it runs (port of
//! `plugins/manifest.py`).

use std::path::Path;

use serde_json::Value;

pub const KIND_STANDALONE: &str = "standalone";
pub const KIND_BACKEND: &str = "backend";
pub const KIND_EXCLUSIVE: &str = "exclusive";
pub const KIND_PLATFORM: &str = "platform";
pub const KIND_MODEL_PROVIDER: &str = "model-provider";
pub const KINDS: &[&str] =
    &[KIND_STANDALONE, KIND_BACKEND, KIND_EXCLUSIVE, KIND_PLATFORM, KIND_MODEL_PROVIDER];
pub const SUPPORTED_MANIFEST_VERSION: i64 = 1;
pub const DASHBOARD_SUFFIX: &str = ".html";
/// Directories under a plugins root that are not plugins.
pub const RESERVED_DIRS: &[&str] = &["model-providers", "shell-hooks"];

#[derive(Debug, Clone, PartialEq)]
pub struct ManifestError(pub String);

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ManifestError {}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub kind: String,
    pub category: String,
    pub manifest_version: i64,
    pub requires_env: Vec<String>,
    pub provides_tools: Vec<String>,
    pub provides_hooks: Vec<String>,
    pub pip_dependencies: Vec<String>,
    pub dashboard_title: String,
    pub dashboard_page: String,
    /// The whole document (`hooks:` and anything else this runtime reads from it).
    pub raw: Value,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().map(crate::mcp::py_str).collect(),
        _ => Vec::new(),
    }
}

fn text(value: Option<&Value>) -> String {
    value.filter(|v| crate::truthy(v)).map(crate::mcp::py_str).unwrap_or_default()
}

/// A plugin name is one directory name: lowercase, digits, hyphens, underscores.
pub fn validate_plugin_name(name: &str) -> Result<String, ManifestError> {
    let name = name.trim();
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !first_ok || !rest_ok || name.len() > 64 {
        return Err(ManifestError(format!(
            "invalid plugin name '{name}': use lowercase letters, digits, hyphens and underscores"
        )));
    }
    Ok(name.to_string())
}

fn dashboard(value: Option<&Value>, name: &str) -> Result<(String, String), ManifestError> {
    let value = match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok((String::new(), String::new())),
        Some(Value::String(s)) if s.is_empty() => return Ok((String::new(), String::new())),
        Some(Value::Object(o)) if o.is_empty() => return Ok((String::new(), String::new())),
        Some(Value::String(s)) => serde_json::json!({"page": s}),
        Some(v) => v.clone(),
    };
    let Some(map) = value.as_object() else {
        return Err(ManifestError(format!(
            "plugin '{name}': `dashboard` must be a mapping with a `page` key"
        )));
    };
    let entry = text(map.get("page")).trim().to_string();
    if entry.is_empty() {
        return Err(ManifestError(format!("plugin '{name}': `dashboard` needs a `page`")));
    }
    let normalized = entry.replace('\\', "/");
    if entry.starts_with('/')
        || entry.starts_with('\\')
        || normalized.split('/').any(|p| p == "..")
        || entry.contains(':')
    {
        return Err(ManifestError(format!(
            "plugin '{name}': dashboard page '{entry}' must stay inside the plugin"
        )));
    }
    if !entry.to_lowercase().ends_with(DASHBOARD_SUFFIX) {
        return Err(ManifestError(format!(
            "plugin '{name}': dashboard page '{entry}' must be a {DASHBOARD_SUFFIX} file"
        )));
    }
    let title =
        map.get("title").filter(|t| crate::truthy(t)).map(crate::mcp::py_str).unwrap_or(name.to_string());
    Ok((title, entry))
}

pub fn parse_manifest(data: &Value, fallback_name: &str) -> Result<PluginManifest, ManifestError> {
    let Some(map) = data.as_object() else {
        return Err(ManifestError("plugin.yaml must be a mapping".into()));
    };
    let raw_name =
        map.get("name").filter(|n| crate::truthy(n)).map(crate::mcp::py_str).unwrap_or(fallback_name.into());
    let name = validate_plugin_name(&raw_name)?;
    let kind = map
        .get("kind")
        .filter(|k| crate::truthy(k))
        .map(crate::mcp::py_str)
        .unwrap_or(KIND_STANDALONE.into());
    if !KINDS.contains(&kind.as_str()) {
        return Err(ManifestError(format!(
            "unknown plugin kind '{kind}'; valid kinds: {}",
            KINDS.join(", ")
        )));
    }
    let category = text(map.get("category")).trim().to_string();
    if kind == KIND_EXCLUSIVE && category.is_empty() {
        return Err(ManifestError(format!(
            "plugin '{name}' is of kind 'exclusive', which needs a category: at most one plugin of a \
             category can be active at a time"
        )));
    }
    let (dashboard_title, dashboard_page) = dashboard(map.get("dashboard"), &name)?;
    let manifest_version = match map.get("manifest_version") {
        None | Some(Value::Null) => SUPPORTED_MANIFEST_VERSION,
        Some(v) if !crate::truthy(v) => SUPPORTED_MANIFEST_VERSION,
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => {
            s.trim().parse().map_err(|_| ManifestError("manifest_version must be an integer".into()))?
        }
        Some(_) => return Err(ManifestError("manifest_version must be an integer".into())),
    };
    if manifest_version > SUPPORTED_MANIFEST_VERSION {
        return Err(ManifestError(format!(
            "plugin '{name}' needs manifest version {manifest_version}; this release supports \
             {SUPPORTED_MANIFEST_VERSION}. Upgrade the agent to use it."
        )));
    }
    Ok(PluginManifest {
        version: map
            .get("version")
            .filter(|v| crate::truthy(v))
            .map(crate::mcp::py_str)
            .unwrap_or("0.0.0".into()),
        description: text(map.get("description")),
        author: text(map.get("author")),
        kind,
        category,
        manifest_version,
        requires_env: strings(map.get("requires_env")),
        provides_tools: strings(map.get("provides_tools")),
        provides_hooks: strings(map.get("provides_hooks")),
        pip_dependencies: strings(map.get("pip_dependencies")),
        dashboard_title,
        dashboard_page,
        raw: data.clone(),
        name,
    })
}

pub fn load_manifest(plugin_dir: &Path) -> Result<PluginManifest, ManifestError> {
    let path = plugin_dir.join("plugin.yaml");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| ManifestError(format!("cannot read {}: {e}", path.display())))?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&text)
        .map_err(|e| ManifestError(format!("{} is not valid YAML: {e}", path.display())))?;
    let data = serde_json::to_value(yaml).unwrap_or(Value::Null);
    let fallback = plugin_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    parse_manifest(&data, &fallback)
}
