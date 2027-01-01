//! # System Configuration Loader & Setup Wizard
//!
//! This module handles provider API templates (Ollama, OpenAI, Gemini, etc.),
//! global execution settings (sandbox modes, token headroom), and the CLI configuration wizard.

use anyhow::{Context, Result};

use directories::ProjectDirs;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::PathBuf;

mod setup;
pub use setup::interactive_setup;

use crate::core::verify::VerifyConfig;
use crate::tools::confine::ConfineConfig;
use crate::tools::policy::PermissionRules;
use crate::tools::sandbox::SandboxMode;
use crate::tools::swarm::SwarmConfig;

/// Write a file only the current user can read. Used for anything holding keys or transcripts.
pub fn write_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    restrict(path, 0o600); // the file may have existed with wider permissions
    file.write_all(contents)
}

/// Create a directory only the current user can enter.
pub fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    restrict(path, 0o700);
    Ok(())
}

#[cfg(unix)]
pub(crate) fn restrict(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
pub(crate) fn restrict(_path: &std::path::Path, _mode: u32) {}

/// Determines which HTTP path and payload schema the adapter uses for a provider.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApiFormat {
    /// Standard OpenAI-compatible: POST /v1/chat/completions
    #[default]
    OpenAiCompatible,
    /// Ollama native format: POST /api/chat
    OllamaNative,
}

impl fmt::Display for ApiFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiFormat::OpenAiCompatible => write!(f, "OpenAI-compatible"),
            ApiFormat::OllamaNative => write!(f, "Ollama native"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Provider {
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_format: ApiFormat,
}

impl Provider {
    /// A request for the models this provider offers, which also shows whether it answers.
    pub fn list_models(
        &self,
        client: &Client,
        timeout: std::time::Duration,
    ) -> reqwest::RequestBuilder {
        let base = self.base_url.trim_end_matches('/');
        let path = match self.api_format {
            ApiFormat::OpenAiCompatible => "/models",
            ApiFormat::OllamaNative if base.ends_with("/api") => "/tags",
            ApiFormat::OllamaNative => "/api/tags",
        };
        let url = if base.ends_with(path) {
            base.to_string()
        } else {
            format!("{base}{path}")
        };
        let request = client.get(url).timeout(timeout);
        match &self.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_hint = match &self.api_key {
            Some(k) if !k.is_empty() => {
                format!(" [key: {}***]", k.chars().take(4).collect::<String>())
            }
            _ => " [no key]".to_string(),
        };
        write!(
            f,
            "{} → {} ({}){}",
            self.name, self.base_url, self.api_format, key_hint
        )
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AppConfig {
    pub providers: Vec<Provider>,
    pub active_provider: String,
    pub active_model: String,
    /// Override the auto-detected context window (in tokens).
    pub context_window_override: Option<usize>,
    /// Tokens reserved for the model's generated response. Default: 2048.
    pub response_headroom: Option<usize>,
    /// Sandbox mode for tool execution.
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    /// Optional user-defined thinking level for reasoning models.
    #[serde(default)]
    pub thinking_level: Option<String>,
    /// Enable OpenTelemetry tracing export to Logfire. Default: false.
    #[serde(default)]
    pub enable_telemetry: bool,
    /// Saved Logfire API write token. Reused across sessions until edited.
    #[serde(default)]
    pub logfire_token: Option<String>,
    /// Standing allow/deny rules for tool calls.
    #[serde(default)]
    pub permissions: PermissionRules,
    /// How changes are checked.
    #[serde(default)]
    pub verify: VerifyConfig,
    /// Limits for subagents.
    #[serde(default)]
    pub swarm: SwarmConfig,
    /// Where shell commands may write.
    #[serde(default)]
    pub confine: ConfineConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            providers: vec![],
            active_provider: "auto".to_string(),
            active_model: "gpt-4o".to_string(),
            context_window_override: None,
            response_headroom: Some(2048),
            sandbox_mode: SandboxMode::Local,
            thinking_level: None,
            enable_telemetry: false,
            logfire_token: None,
            permissions: PermissionRules::default(),
            verify: VerifyConfig::default(),
            swarm: SwarmConfig::default(),
            confine: ConfineConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn get_active_provider(&self) -> Result<Provider> {
        self.providers
            .iter()
            .find(|p| p.name == self.active_provider)
            .cloned()
            .context("Active provider not found in config")
    }

    pub async fn resolve_best_provider(&self, client: &Client) -> Provider {
        // 1. If active_provider is not "auto", try to get it.
        if self.active_provider != "auto"
            && let Some(p) = self
                .providers
                .iter()
                .find(|p| p.name == self.active_provider)
        {
            tracing::info!("Probing active provider '{}' ({})", p.name, p.base_url);
            if !check_provider_health(client, p).await {
                tracing::warn!("Provider '{}' does not answer; trying it anyway", p.name);
            }
            return p.clone();
        }

        // 2. We are in "auto" mode. Probe all configured providers to find the best online candidate.
        let mut candidates = Vec::new();
        for p in &self.providers {
            tracing::info!("Probing candidate '{}' ({})", p.name, p.base_url);
            if check_provider_health(client, p).await {
                candidates.push(p.clone());
            }
        }

        if candidates.is_empty() {
            // Absolutely everything is offline, fall back to active_provider config if possible
            if let Some(p) = self
                .providers
                .iter()
                .find(|p| p.name == self.active_provider)
            {
                return p.clone();
            }
            if !self.providers.is_empty() {
                return self.providers[0].clone();
            }
            // Absolute fallback template
            return Provider {
                name: "Ollama (Local)".to_string(),
                base_url: "http://localhost:11434".to_string(),
                api_key: None,
                api_format: ApiFormat::OllamaNative,
            };
        }

        // 3. Sort candidates: local (localhost/127.0.0.1) first, local LAN next, cloud last
        candidates.sort_by_key(|p| {
            let url = p.base_url.to_lowercase();
            if url.contains("localhost") || url.contains("127.0.0.1") || url.contains("::1") {
                0
            } else if url.contains("192.168.") || url.contains("10.") || url.contains("172.16.") {
                1
            } else {
                2
            }
        });

        let chosen = candidates[0].clone();
        tracing::info!("Routed requests to '{}' ({})", chosen.name, chosen.base_url);
        chosen
    }

    /// Response headroom with fallback default.
    pub fn effective_headroom(&self) -> usize {
        self.response_headroom.unwrap_or(2048)
    }

    pub fn save(&self) -> Result<()> {
        let config_dir = get_config_dir()?;
        fs::create_dir_all(&config_dir)?;
        let config_file = config_dir.join("config.toml");
        let toml_str = toml::to_string(self)?;
        write_private(&config_file, toml_str.as_bytes())?;
        Ok(())
    }
}

pub async fn check_provider_health(client: &Client, provider: &Provider) -> bool {
    let request = provider.list_models(client, std::time::Duration::from_secs(5));
    request.send().await.is_ok_and(|response| {
        response.status().is_success() || response.status() == reqwest::StatusCode::UNAUTHORIZED
    })
}

pub fn get_config_dir() -> Result<PathBuf> {
    if let Ok(val) = std::env::var("HELIX_HOME") {
        let val = val.trim();
        if !val.is_empty() {
            return Ok(PathBuf::from(val).join("config"));
        }
    }
    if let Some(proj_dirs) = ProjectDirs::from("com", "helix", "helix") {
        let dir = proj_dirs.config_dir().to_path_buf();
        if dir.exists() || fs::create_dir_all(&dir).is_ok() {
            return Ok(dir);
        }
    }
    let temp = std::env::temp_dir().join("helix_config");
    let _ = fs::create_dir_all(&temp);
    Ok(temp)
}

pub fn get_state_dir() -> Result<PathBuf> {
    if let Ok(val) = std::env::var("HELIX_HOME") {
        let val = val.trim();
        if !val.is_empty() {
            return Ok(PathBuf::from(val).join("state"));
        }
    }
    if let Some(proj_dirs) = ProjectDirs::from("com", "helix", "helix") {
        let dir = proj_dirs
            .state_dir()
            .unwrap_or_else(|| proj_dirs.data_dir())
            .to_path_buf();
        if dir.exists() || fs::create_dir_all(&dir).is_ok() {
            return Ok(dir);
        }
    }
    let temp = std::env::temp_dir().join("helix_state");
    let _ = fs::create_dir_all(&temp);
    Ok(temp)
}

pub fn get_data_dir() -> Result<PathBuf> {
    if let Ok(val) = std::env::var("HELIX_HOME") {
        let val = val.trim();
        if !val.is_empty() {
            return Ok(PathBuf::from(val).join("data"));
        }
    }
    if let Some(proj_dirs) = ProjectDirs::from("com", "helix", "helix") {
        let dir = proj_dirs.data_dir().to_path_buf();
        if dir.exists() || fs::create_dir_all(&dir).is_ok() {
            return Ok(dir);
        }
    }
    let temp = std::env::temp_dir().join("helix_data");
    let _ = fs::create_dir_all(&temp);
    Ok(temp)
}

/// Normalizes any Ollama Cloud providers to the official OpenAI-compatible endpoint (<https://ollama.com/v1>).
pub fn normalize_ollama_cloud_providers(config: &mut AppConfig) -> bool {
    let mut modified = false;
    for p in &mut config.providers {
        let is_ollama_cloud =
            p.name.eq_ignore_ascii_case("Ollama Cloud") || p.base_url.contains("ollama.com");
        if is_ollama_cloud {
            if p.api_format != ApiFormat::OpenAiCompatible {
                p.api_format = ApiFormat::OpenAiCompatible;
                modified = true;
            }
            let base = p.base_url.trim_end_matches('/');
            if base == "https://ollama.com"
                || base == "http://ollama.com"
                || base == "https://ollama.com/api"
                || base == "http://ollama.com/api"
                || base.ends_with("/api")
                || !base.ends_with("/v1")
            {
                p.base_url = "https://ollama.com/v1".to_string();
                modified = true;
            }
            if p.api_key.is_none()
                && let Ok(key) = std::env::var("OLLAMA_API_KEY")
                && !key.trim().is_empty()
            {
                p.api_key = Some(key.trim().to_string());
                modified = true;
            }
        }
    }
    modified
}

/// Settings from environment variables, which take precedence over the file.
struct Overrides {
    openai: Option<String>,
    openrouter: Option<String>,
    anthropic: Option<String>,
    ollama_cloud: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    thinking: Option<String>,
    context_window: Option<usize>,
    headroom: Option<usize>,
}

impl Overrides {
    fn from_env() -> Self {
        let first = |names: &[&str]| {
            names
                .iter()
                .filter_map(|name| std::env::var(name).ok())
                .find(|value| !value.trim().is_empty())
        };
        let number = |names: &[&str]| first(names)?.trim().parse().ok();
        Self {
            openai: first(&["OPENAI_API_KEY"]),
            openrouter: first(&["OPENROUTER_API_KEY"]),
            anthropic: first(&["ANTHROPIC_API_KEY"]),
            ollama_cloud: first(&["OLLAMA_API_KEY"]),
            model: first(&["HELIX_MODEL"]),
            base_url: first(&["HELIX_API_BASE", "OPENAI_BASE_URL"]),
            thinking: first(&["HELIX_THINKING_LEVEL", "REASONING_EFFORT"]),
            context_window: number(&["HELIX_CONTEXT_WINDOW"]),
            headroom: number(&["HELIX_RESPONSE_HEADROOM", "HELIX_MAX_TOKENS"]),
        }
    }

    fn any_key(&self) -> Option<&String> {
        self.openai
            .as_ref()
            .or(self.openrouter.as_ref())
            .or(self.anthropic.as_ref())
            .or(self.ollama_cloud.as_ref())
    }

    fn apply_to(self, config: &mut AppConfig) {
        let key = self.any_key().cloned();
        let active = config.active_provider.clone();
        if let Some(provider) = config.providers.iter_mut().find(|p| p.name == active) {
            provider.base_url = self.base_url.unwrap_or(provider.base_url.clone());
            provider.api_key = key.or(provider.api_key.take());
        }
        if let Some(model) = self.model {
            config.active_model = model;
        }
        config.thinking_level = self.thinking.or(config.thinking_level.take());
        config.context_window_override = self.context_window.or(config.context_window_override);
        config.response_headroom = self.headroom.or(config.response_headroom);
    }

    /// A configuration from the environment alone.
    fn into_config(self) -> AppConfig {
        let key = self.any_key().cloned();
        let (name, url, key, model) = if let Some(url) = &self.base_url {
            ("Custom", url.as_str(), key, "gpt-4o")
        } else if let Some(key) = self.ollama_cloud {
            let url = "https://ollama.com/v1";
            ("Ollama Cloud", url, Some(key), "gemma4:31b")
        } else if self.openrouter.is_none()
            && let Some(key) = self.openai
        {
            ("OpenAI", "https://api.openai.com/v1", Some(key), "gpt-4o")
        } else if let Some(key) = self.openrouter.or(self.anthropic) {
            let url = "https://openrouter.ai/api/v1";
            ("OpenRouter", url, Some(key), "anthropic/claude-3.7-sonnet")
        } else {
            ("Ollama (Local)", "http://localhost:11434", None, "llama3.2")
        };
        let api_format = match name {
            "Ollama (Local)" => ApiFormat::OllamaNative,
            _ => ApiFormat::OpenAiCompatible,
        };
        AppConfig {
            providers: vec![Provider {
                name: name.to_string(),
                base_url: url.to_string(),
                api_key: key,
                api_format,
            }],
            active_provider: name.to_string(),
            active_model: self.model.unwrap_or_else(|| model.to_string()),
            context_window_override: self.context_window,
            response_headroom: self.headroom.or(Some(2048)),
            thinking_level: self.thinking,
            ..AppConfig::default()
        }
    }
}

/// The saved configuration, else one from the environment, else ask the user.
pub fn load_config() -> Result<AppConfig> {
    use std::io::IsTerminal;
    let overrides = Overrides::from_env();

    let config_file = get_config_dir()?.join("config.toml");
    if config_file.exists() {
        // Files written by older versions were readable by other users.
        restrict(&config_file, 0o600);
        let content = fs::read_to_string(&config_file)?;
        // Never fall back to defaults here: that would silently drop the user's deny rules
        // and sandbox choice.
        let mut config: AppConfig = toml::from_str(&content).map_err(|e| {
            anyhow::anyhow!("Invalid configuration in {}: {e}", config_file.display())
        })?;
        overrides.apply_to(&mut config);
        if normalize_ollama_cloud_providers(&mut config) {
            let _ = config.save();
        }
        return Ok(config);
    }

    let nobody_to_ask = !std::io::stdin().is_terminal()
        || ["NON_INTERACTIVE", "HELIX_YES", "CI"]
            .iter()
            .any(|name| std::env::var(name).is_ok());
    if nobody_to_ask || overrides.any_key().is_some() || overrides.base_url.is_some() {
        return Ok(overrides.into_config());
    }
    setup::first_run()
}

/// Enough of a secret to recognize it.
pub fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let part = |range: &[char]| range.iter().collect::<String>();
    format!(
        "{}***{}",
        part(&chars[..4]),
        part(&chars[chars.len() - 4..])
    )
}

/// Switch to a pre-configured provider by name (no password re-entry).
pub fn switch_provider(
    config: &mut AppConfig,
    provider_name: &str,
    model: Option<&str>,
) -> Result<()> {
    if provider_name.eq_ignore_ascii_case("auto") {
        config.active_provider = "auto".to_string();
        if let Some(m) = model {
            config.active_model = m.to_string();
        }
        config.save()?;
        return Ok(());
    }
    let found = config
        .providers
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(provider_name));
    match found {
        Some(p) => {
            config.active_provider = p.name.clone();
            if let Some(m) = model {
                config.active_model = m.to_string();
            }
            config.save()?;
            Ok(())
        }
        None => anyhow::bail!(
            "Provider '{}' not found. Available: {}",
            provider_name,
            config
                .providers
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_telemetry_config_defaults() {
        let toml_str = r#"
            active_provider = "Ollama"
            active_model = "llama3.2"
            providers = []
        "#;
        let config: AppConfig = toml::from_str(toml_str).expect("deserialize config");
        assert!(
            !config.enable_telemetry,
            "Telemetry should be false by default"
        );
        assert_eq!(
            config.logfire_token, None,
            "Logfire token should be None by default"
        );
    }

    #[test]
    fn test_telemetry_config_persistence_roundtrip() {
        let config = AppConfig {
            providers: vec![],
            active_provider: "Ollama".to_string(),
            active_model: "llama3.2".to_string(),
            context_window_override: None,
            response_headroom: Some(2048),
            sandbox_mode: SandboxMode::Local,
            thinking_level: None,
            enable_telemetry: true,
            permissions: PermissionRules {
                allow: vec!["bash:cargo test*".to_string()],
                deny: vec!["read_file:.env".to_string()],
            },
            logfire_token: Some("logfire_test_token_12345".to_string()),
            ..AppConfig::default()
        };

        let serialized = toml::to_string(&config).expect("serialize config");
        let deserialized: AppConfig = toml::from_str(&serialized).expect("deserialize config");

        assert!(deserialized.enable_telemetry);
        assert_eq!(
            deserialized.logfire_token.as_deref(),
            Some("logfire_test_token_12345")
        );
    }

    #[test]
    fn secrets_are_masked_by_characters() {
        assert_eq!(mask("short"), "***");
        assert_eq!(mask("abcd1234efgh"), "abcd***efgh");
        assert_eq!(mask("äöüß12345678"), "äöüß***5678");
    }

    fn overrides() -> Overrides {
        Overrides {
            openai: None,
            openrouter: None,
            anthropic: None,
            ollama_cloud: None,
            model: None,
            base_url: None,
            thinking: None,
            context_window: None,
            headroom: None,
        }
    }

    #[test]
    fn the_environment_alone_is_enough() {
        let key = || Some("k".to_string());
        let config = overrides().into_config();
        assert_eq!(config.active_provider, "Ollama (Local)");
        assert_eq!(config.providers[0].api_format, ApiFormat::OllamaNative);

        let named = |o: Overrides| o.into_config().active_provider;
        let o = overrides;
        assert_eq!(
            named(Overrides {
                openai: key(),
                ..o()
            }),
            "OpenAI"
        );
        assert_eq!(
            named(Overrides {
                anthropic: key(),
                ..o()
            }),
            "OpenRouter"
        );
        let both = Overrides {
            openai: key(),
            openrouter: key(),
            ..o()
        };
        assert_eq!(named(both), "OpenRouter");
        let cloud = Overrides {
            ollama_cloud: key(),
            openai: key(),
            ..o()
        };
        assert_eq!(named(cloud), "Ollama Cloud");

        let custom = Overrides {
            base_url: Some("http://proxy/v1".into()),
            anthropic: key(),
            model: Some("m".into()),
            ..o()
        };
        let config = custom.into_config();
        let provider = &config.providers[0];
        assert_eq!(
            (provider.name.as_str(), &provider.api_key),
            ("Custom", &key())
        );
        assert_eq!(config.active_model, "m");
    }

    #[test]
    fn the_environment_overrides_only_what_it_names() {
        let saved = Overrides {
            openai: Some("old".into()),
            ..overrides()
        }
        .into_config();
        let mut config = saved.clone();
        overrides().apply_to(&mut config);
        assert_eq!(config.providers[0].api_key.as_deref(), Some("old"));
        assert_eq!(config.active_model, saved.active_model);

        let changed = Overrides {
            openai: Some("new".into()),
            thinking: Some("low".into()),
            ..overrides()
        };
        changed.apply_to(&mut config);
        assert_eq!(config.providers[0].api_key.as_deref(), Some("new"));
        assert_eq!(config.providers[0].base_url, saved.providers[0].base_url);
        assert_eq!(config.thinking_level.as_deref(), Some("low"));
    }

    #[test]
    fn models_are_listed_at_the_right_address() {
        let client = Client::new();
        let url = |base: &str, api_format| {
            let provider = Provider {
                name: "p".into(),
                base_url: base.into(),
                api_key: None,
                api_format,
            };
            let request = provider.list_models(&client, std::time::Duration::from_secs(1));
            request.build().unwrap().url().to_string()
        };
        use ApiFormat::{OllamaNative, OpenAiCompatible};
        assert_eq!(url("http://h/v1/", OpenAiCompatible), "http://h/v1/models");
        assert_eq!(
            url("http://h/v1/models", OpenAiCompatible),
            "http://h/v1/models"
        );
        for base in ["http://h", "http://h/api", "http://h/api/tags"] {
            assert_eq!(url(base, OllamaNative), "http://h/api/tags", "{base}");
        }
    }

    #[test]
    fn test_env_overrides_in_load_config() {
        unsafe {
            std::env::set_var("NON_INTERACTIVE", "1");
            std::env::set_var("HELIX_API_BASE", "https://proxy.example.com/v1");
            std::env::set_var("OPENAI_API_KEY", "test-key");
            std::env::set_var("HELIX_MODEL", "test-model-64k");
            std::env::set_var("HELIX_THINKING_LEVEL", "high");
            std::env::set_var("HELIX_CONTEXT_WINDOW", "65536");
            std::env::set_var("HELIX_RESPONSE_HEADROOM", "8192");
        }

        let loaded = load_config().expect("load_config should succeed with env vars");
        assert_eq!(loaded.active_model, "test-model-64k");
        assert_eq!(loaded.thinking_level.as_deref(), Some("high"));
        assert_eq!(loaded.context_window_override, Some(65536));
        assert_eq!(loaded.response_headroom, Some(8192));

        // Clean up env vars
        unsafe {
            std::env::remove_var("NON_INTERACTIVE");
            std::env::remove_var("HELIX_API_BASE");
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("HELIX_MODEL");
            std::env::remove_var("HELIX_THINKING_LEVEL");
            std::env::remove_var("HELIX_CONTEXT_WINDOW");
            std::env::remove_var("HELIX_RESPONSE_HEADROOM");
        }
    }
}
