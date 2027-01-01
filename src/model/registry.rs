//! How many tokens the active model can take.
//!
//! In this order: the user's `context_window_override`, the list of known models, a size in the
//! model's name, what the provider says, OpenRouter's public catalogue, and a cautious guess.

use reqwest::Client;
use serde_json::Value;

use crate::config::{ApiFormat, AppConfig, Provider};

const FALLBACK_CONTEXT_WINDOW: usize = 16_384;

const KNOWN_MODELS: &[(&str, usize)] = &[
    // Anthropic Claude
    ("claude-3-7-sonnet", 200_000),
    ("claude-3.7-sonnet", 200_000),
    ("claude-3-5-sonnet", 200_000),
    ("claude-3.5-sonnet", 200_000),
    ("claude-3-5-haiku", 200_000),
    ("claude-3.5-haiku", 200_000),
    ("claude-3-opus", 200_000),
    ("claude-3-haiku", 200_000),
    ("claude-2.1", 200_000),
    ("claude-2", 100_000),
    // OpenAI
    ("gpt-4.5", 128_000),
    ("gpt-4o-mini", 128_000),
    ("gpt-4o", 128_000),
    ("gpt-4-turbo", 128_000),
    ("o1-mini", 128_000),
    ("o1-preview", 128_000),
    ("o1", 200_000),
    ("o3-mini", 200_000),
    ("o3", 200_000),
    ("chatgpt-4o", 128_000),
    ("gpt-4-32k", 32_768),
    ("gpt-4", 8_192),
    ("gpt-3.5-turbo-16k", 16_384),
    ("gpt-3.5-turbo", 16_384),
    // DeepSeek
    ("deepseek-r1", 128_000),
    ("deepseek-reasoner", 128_000),
    ("deepseek-chat", 128_000),
    ("deepseek-v3", 128_000),
    ("deepseek-coder-v2", 128_000),
    ("deepseek-coder", 64_000),
    // Google Gemini
    ("gemini-2.0-flash", 1_048_576),
    ("gemini-2.0-pro", 2_097_152),
    ("gemini-1.5-pro", 2_097_152),
    ("gemini-1.5-flash-8b", 1_048_576),
    ("gemini-1.5-flash", 1_048_576),
    ("gemini-pro", 32_768),
    // Meta Llama
    ("llama-3.3", 131_072),
    ("llama3.3", 131_072),
    ("llama-3.2", 131_072),
    ("llama3.2", 131_072),
    ("llama-3.1", 131_072),
    ("llama3.1", 131_072),
    ("llama-3", 8_192),
    ("llama3", 8_192),
    ("llama-2", 4_096),
    ("llama2", 4_096),
    ("code-llama", 16_384),
    ("codellama", 16_384),
    // Qwen
    ("qwen2.5-coder", 131_072),
    ("qwen2.5", 131_072),
    ("qwen-2.5", 131_072),
    ("qwen2", 32_768),
    ("qwq", 32_768),
    // Mistral
    ("codestral", 32_768),
    ("mistral-large", 128_000),
    ("mistral-small", 32_768),
    ("mistral-nemo", 128_000),
    ("pixtral", 128_000),
    ("mixtral-8x22b", 65_536),
    ("mixtral-8x7b", 32_768),
    ("mistral-7b", 32_768),
    // Cohere
    ("command-r-plus", 128_000),
    ("command-r+", 128_000),
    ("command-r", 128_000),
    // Gemma & Google Open Models
    ("gemma4", 131_072),
    ("gemma-4", 131_072),
    ("gemma3", 131_072),
    ("gemma-3", 131_072),
    ("gemma2", 8_192),
    ("gemma-2", 8_192),
    // Ollama Cloud & OSS Models
    ("gpt-oss", 131_072),
    // xAI Grok
    ("grok-2", 131_072),
    ("grok", 131_072),
];

/// Fast offline lookup for known model names and variations.
pub fn lookup_known_model(model: &str) -> Option<usize> {
    let clean = model.to_lowercase().replace('_', "-");
    let model_name = clean.split('/').next_back().unwrap_or(&clean);
    let base_name = model_name.split(':').next().unwrap_or(model_name);

    for (pattern, ctx) in KNOWN_MODELS {
        if model_name.contains(pattern) || base_name.contains(pattern) {
            return Some(*ctx);
        }
    }
    None
}

/// A size in the name of the model, such as `my-model-128k`.
pub fn parse_context_from_name(model: &str) -> Option<usize> {
    let lower = model.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find_map(|word| {
            let (word, unit) = match word.strip_suffix('k') {
                Some(word) => (word, 1_000),
                None => (word.strip_suffix('m')?, 1_000_000),
            };
            let digits = word.trim_start_matches(|c: char| !c.is_ascii_digit());
            let number: usize = digits.parse().ok()?;
            match (number, unit) {
                (4.., 1_000) if number.is_power_of_two() => Some(number * 1_024),
                (4.., 1_000) | (1..=10, 1_000_000) => Some(number * unit),
                _ => None,
            }
        })
}

/// Dynamically determine response headroom based on model size and reasoning level.
pub fn resolve_headroom(
    model_window: usize,
    thinking_level: Option<&str>,
    model_name: &str,
) -> usize {
    let model_lower = model_name.to_lowercase();
    let is_reasoning_model = model_lower.contains("o1")
        || model_lower.contains("o3")
        || model_lower.contains("r1")
        || model_lower.contains("reasoner")
        || model_lower.contains("qwq");

    let is_thinking_active = thinking_level
        .map(|l| {
            let s = l.to_lowercase();
            s != "off" && s != "disabled" && s != "0"
        })
        .unwrap_or(false);

    let base_headroom = if is_reasoning_model || is_thinking_active {
        if let Some(level) = thinking_level {
            if let Ok(budget) = level.parse::<usize>() {
                budget + 4096
            } else if level.eq_ignore_ascii_case("high") {
                16_384
            } else if level.eq_ignore_ascii_case("medium") {
                8_192
            } else {
                4_096
            }
        } else {
            // Default for reasoning models
            12_288
        }
    } else if model_window >= 100_000 {
        8_192
    } else if model_window >= 32_000 {
        4_096
    } else if model_window >= 16_000 {
        2_048
    } else {
        (model_window / 4).clamp(512, 1024)
    };

    // Ensure headroom never consumes more than 30% of total context window
    base_headroom.min(model_window * 3 / 10).max(512)
}

// ──────────────────────────────────────────────
// Public entry point
// ──────────────────────────────────────────────

/// Largest context requested from a local Ollama server unless the user overrides it. The whole
/// window is allocated in RAM/VRAM up front, so a model's advertised 128k rarely fits.
const LOCAL_OLLAMA_WINDOW: usize = 16_384;

/// Resolve the context window for the currently active model.
pub async fn resolve_context_window(config: &AppConfig, client: &Client) -> usize {
    if let Some(window) = config.context_window_override {
        return window;
    }
    // The active provider may be "auto" or a name that is not configured, so the limit must depend
    // on the provider that will really answer.
    let named = config
        .providers
        .iter()
        .find(|provider| provider.name == config.active_provider);
    let provider = match named {
        Some(provider) => provider.clone(),
        None => config.resolve_best_provider(client).await,
    };
    let window = detect_context_window(&provider, &config.active_model, client).await;
    let is_local_ollama =
        provider.api_format == ApiFormat::OllamaNative && !config.active_model.ends_with("cloud");
    if is_local_ollama {
        window.min(LOCAL_OLLAMA_WINDOW)
    } else {
        window
    }
}

async fn detect_context_window(provider: &Provider, model: &str, client: &Client) -> usize {
    if let Some(window) = lookup_known_model(model).or_else(|| parse_context_from_name(model)) {
        tracing::info!(window, model, "Context window known from the name");
        return window;
    }
    let told = match provider.api_format {
        ApiFormat::OllamaNative => ask_ollama(provider, model, client).await,
        ApiFormat::OpenAiCompatible => ask_provider(provider, model, client).await,
    };
    if let Some(window) = told {
        tracing::info!(
            window,
            model,
            provider = provider.name,
            "Context window told"
        );
        return window;
    }
    if let Some(window) = ask_openrouter(model, client).await {
        tracing::info!(
            window,
            model,
            "Context window found in OpenRouter's catalogue"
        );
        return window;
    }
    tracing::warn!(
        model,
        "Unknown context window; using {FALLBACK_CONTEXT_WINDOW}"
    );
    FALLBACK_CONTEXT_WINDOW
}

async fn json_from(request: reqwest::RequestBuilder, key: Option<&str>) -> Option<Value> {
    let request = match key {
        Some(key) => request.bearer_auth(key),
        None => request,
    };
    let response = request.send().await.ok()?.error_for_status().ok()?;
    response.json().await.ok()
}

async fn ask_ollama(provider: &Provider, model: &str, client: &Client) -> Option<usize> {
    let base = provider.base_url.trim_end_matches('/');
    let base = base.trim_end_matches("/api");
    let request = client
        .post(format!("{base}/api/show"))
        .json(&serde_json::json!({ "model": model }));
    ollama_window(&json_from(request, provider.api_key.as_deref()).await?)
}

/// `num_ctx` if the model file sets it, else what the model was trained for, which is listed by
/// architecture, e.g. `granite.context_length`.
fn ollama_window(answer: &Value) -> Option<usize> {
    let set = answer["parameters"].as_str().and_then(|parameters| {
        let mut lines = parameters
            .lines()
            .filter_map(|line| line.trim().split_once(' '));
        let (_, value) = lines.find(|(name, _)| *name == "num_ctx")?;
        value.trim().parse().ok()
    });
    set.or_else(|| {
        let info = answer["model_info"].as_object()?;
        let (_, window) = info
            .iter()
            .find(|(key, _)| key.ends_with("context_length"))?;
        Some(window.as_u64()? as usize)
    })
}

async fn ask_provider(provider: &Provider, model: &str, client: &Client) -> Option<usize> {
    let base = provider.base_url.trim_end_matches('/');
    let base = base.trim_end_matches("/models");
    let request = client.get(format!("{base}/models/{model}"));
    let answer = json_from(request, provider.api_key.as_deref()).await?;
    // There is no standard for this, so providers use different names.
    [
        "context_window",
        "context_length",
        "max_context_length",
        "max_model_len",
    ]
    .iter()
    .find_map(|name| answer[name].as_u64())
    .map(|window| window as usize)
}

async fn ask_openrouter(model: &str, client: &Client) -> Option<usize> {
    let request = client.get("https://openrouter.ai/api/v1/models");
    catalogue_window(&json_from(request, None).await?, model)
}

/// The window of the entry with the same name, else of the one with the shortest name that
/// contains it. Names such as `gpt-oss:120b-cloud` are also tried without their endings.
fn catalogue_window(catalogue: &Value, model: &str) -> Option<usize> {
    let model = model.to_lowercase();
    let model = model.trim_end_matches("-cloud");
    let family = model.split(':').next().unwrap_or(model);
    if family.is_empty() {
        return None;
    }
    let entries: Vec<(String, usize)> = catalogue["data"]
        .as_array()?
        .iter()
        .filter_map(|entry| {
            let window = entry["context_length"].as_u64()? as usize;
            Some((entry["id"].as_str()?.to_lowercase(), window))
        })
        .collect();
    let same = |id: &str| id == model || id.rsplit('/').next() == Some(model);
    entries
        .iter()
        .find(|(id, _)| same(id))
        .or_else(|| {
            entries
                .iter()
                .filter(|(id, _)| id.contains(family))
                .min_by_key(|(id, _)| id.len())
        })
        .map(|(_, window)| *window)
}

/// A client that gives up early, because the lookup delays the start.
pub fn build_lookup_client() -> Client {
    Client::builder()
        .user_agent(concat!("helix/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("valid client options")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lookup_known_models() {
        assert_eq!(
            lookup_known_model("claude-3-7-sonnet-20250219"),
            Some(200_000)
        );
        assert_eq!(
            lookup_known_model("anthropic/claude-3.5-sonnet"),
            Some(200_000)
        );
        assert_eq!(lookup_known_model("gpt-4o"), Some(128_000));
        assert_eq!(lookup_known_model("o1-mini"), Some(128_000));
        assert_eq!(lookup_known_model("deepseek-ai/deepseek-r1"), Some(128_000));
        assert_eq!(lookup_known_model("gemini-2.0-flash"), Some(1_048_576));
        assert_eq!(lookup_known_model("qwen2.5-coder:32b"), Some(131_072));
    }

    #[test]
    fn test_parse_context_from_name() {
        assert_eq!(
            parse_context_from_name("my-custom-model-128k"),
            Some(131_072)
        );
        assert_eq!(parse_context_from_name("custom-1m"), Some(1_000_000));
        assert_eq!(parse_context_from_name("unknown-model"), None);
        assert_eq!(parse_context_from_name("gpt-x-32k-0613"), Some(32_768));
        assert_eq!(parse_context_from_name("Yi-34B-200K"), Some(200_000));
        for name in [
            "llama:8b-q4_k_m",
            "model-3m",
            "phi-2k",
            "smol-135m",
            "k",
            "",
        ] {
            let expected = (name == "model-3m").then_some(3_000_000);
            assert_eq!(parse_context_from_name(name), expected, "{name}");
        }
    }

    #[test]
    fn ollama_tells_the_window() {
        let trained = serde_json::json!({"model_info": {
            "general.architecture": "granite", "granite.context_length": 131072,
        }});
        assert_eq!(ollama_window(&trained), Some(131_072));
        let mut limited = trained.clone();
        limited["parameters"] = "temperature                    0\nnum_ctx      8192".into();
        assert_eq!(ollama_window(&limited), Some(8_192));
        assert_eq!(ollama_window(&serde_json::json!({})), None);
    }

    #[test]
    fn the_closest_catalogue_entry_counts() {
        let catalogue = serde_json::json!({"data": [
            {"id": "x/big-model-instruct", "context_length": 1},
            {"id": "x/big-model", "context_length": 2},
            {"id": "y/other:free", "context_length": 3},
            {"id": "y/broken"},
        ]});
        let window = |model| catalogue_window(&catalogue, model);
        assert_eq!(window("x/big-model"), Some(2));
        assert_eq!(window("big-model:70b-cloud"), Some(2));
        assert_eq!(window("big-model-i"), Some(1));
        assert_eq!(window("Other"), Some(3));
        assert_eq!(window("unheard-of"), None);
        assert_eq!(window(""), None);
    }

    #[tokio::test]
    async fn an_override_needs_no_lookup() {
        let config = AppConfig {
            active_model: "unheard-of".into(),
            context_window_override: Some(5_000),
            ..AppConfig::default()
        };
        let window = resolve_context_window(&config, &build_lookup_client()).await;
        assert_eq!(window, 5_000);
    }

    /// A full window of 128k tokens takes more memory than most computers have free.
    #[tokio::test]
    async fn local_ollama_is_limited_however_it_was_chosen() {
        let provider = |api_format| Provider {
            name: "Ollama (Local)".into(),
            base_url: "http://127.0.0.1:1".into(), // nothing answers here
            api_key: None,
            api_format,
        };
        let client = build_lookup_client();
        for active in ["Ollama (Local)", "auto", "ollama"] {
            let mut config = AppConfig {
                providers: vec![provider(ApiFormat::OllamaNative)],
                active_provider: active.into(),
                active_model: "qwen2.5-coder:32b".into(),
                ..AppConfig::default()
            };
            let window = resolve_context_window(&config, &client).await;
            assert_eq!(window, LOCAL_OLLAMA_WINDOW, "{active}");

            config.providers = vec![provider(ApiFormat::OpenAiCompatible)];
            let window = resolve_context_window(&config, &client).await;
            assert_eq!(window, 131_072, "{active}");
        }
    }

    #[test]
    fn test_resolve_headroom() {
        // Reasoning model gets generous headroom
        assert_eq!(resolve_headroom(128_000, None, "deepseek-r1"), 12_288);
        assert_eq!(resolve_headroom(200_000, None, "o3-mini"), 12_288);
        // Explicit thinking budget
        assert_eq!(
            resolve_headroom(128_000, Some("8192"), "claude-3-7-sonnet"),
            12_288
        );
        // Standard large model (128k) gets 8192
        assert_eq!(resolve_headroom(128_000, None, "gpt-4o"), 8_192);
        // Small model clamped to <= 30% of window
        assert_eq!(resolve_headroom(2_048, None, "tiny-model"), 512);
    }
}
