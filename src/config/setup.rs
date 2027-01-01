//! The setup menu.

use anyhow::Result;
use console::style;
use dialoguer::{Confirm, Input, Password, Select, theme::ColorfulTheme};

use super::{ApiFormat, AppConfig, Provider, check_provider_health, mask};
use crate::core::TelemetryManager;
use crate::tools::sandbox::SandboxMode;

/// Provider templates: (display name, base_url, api_key_required, default_model, format)
const PROVIDER_TEMPLATES: &[(&str, &str, bool, &str, ApiFormat)] = &[
    (
        "Ollama (Local)",
        "http://localhost:11434",
        false,
        "llama3.2",
        ApiFormat::OllamaNative,
    ),
    (
        "Ollama Cloud",
        "https://ollama.com/v1",
        true,
        "gemma4:31b",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "OpenRouter",
        "https://openrouter.ai/api/v1",
        true,
        "anthropic/claude-3.5-sonnet",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "DeepSeek",
        "https://api.deepseek.com/v1",
        true,
        "deepseek-chat",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "OpenAI",
        "https://api.openai.com/v1",
        true,
        "gpt-4o",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "Groq",
        "https://api.groq.com/openai/v1",
        true,
        "llama3-8b-8192",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "Gemini",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        true,
        "gemini-2.5-flash",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "vLLM (Local)",
        "http://localhost:8000/v1",
        false,
        "meta-llama/Llama-3-8b",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "Anthropic (via LiteLLM proxy)",
        "http://localhost:4000/v1",
        false,
        "claude-3-haiku-20240307",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "Custom (OpenAI-compatible)",
        "",
        false,
        "",
        ApiFormat::OpenAiCompatible,
    ),
    (
        "Custom (Ollama native)",
        "",
        false,
        "",
        ApiFormat::OllamaNative,
    ),
];

const BACK: &str = "< Back to main menu";

pub fn first_run() -> Result<AppConfig> {
    println!("\n  {}", style("Helix setup").bold().cyan());
    println!("  Choose the provider and the model that Helix should use.\n");
    interactive_setup(None)
}

/// Show the menu until the user leaves it. Every change is saved at once.
pub fn interactive_setup(existing: Option<AppConfig>) -> Result<AppConfig> {
    let mut config = existing.unwrap_or_default();
    loop {
        let number = |n: Option<usize>| n.map_or("none".to_string(), |n| n.to_string());
        let on = if config.enable_telemetry { "on" } else { "off" };
        let menu = [
            format!(
                "Edit active provider: {} ({})",
                config.active_provider, config.active_model
            ),
            "Add / Configure a new provider from template".to_string(),
            format!("Sandbox (currently: {:?})", config.sandbox_mode),
            format!(
                "Thinking level (currently: {})",
                config.thinking_level.as_deref().unwrap_or("not set")
            ),
            format!(
                "Context window override (currently: {})",
                number(config.context_window_override)
            ),
            format!(
                "Tokens kept for the answer (currently: {})",
                number(config.response_headroom)
            ),
            format!("Logfire telemetry (currently: {on})"),
            "Exit configuration".to_string(),
        ];
        match choose("Helix CLI Configuration Menu", 0, &menu)? {
            0 => edit_provider(&mut config)?,
            1 => add_provider(&mut config)?,
            2 => choose_sandbox(&mut config)?,
            3 => choose_thinking(&mut config)?,
            4 => {
                let current = config.context_window_override;
                if let Some(tokens) = ask_number("Context window in tokens", current)? {
                    config.context_window_override = tokens;
                    save(&config)?;
                }
            }
            5 => {
                let current = config.response_headroom;
                if let Some(tokens) = ask_number("Tokens kept for the answer", current)? {
                    config.response_headroom = tokens;
                    save(&config)?;
                }
            }
            6 => configure_telemetry(&mut config)?,
            _ => return Ok(config),
        }
    }
}

fn save(config: &AppConfig) -> Result<()> {
    config.save()?;
    println!("\n{}", style("✔ Saved.").green());
    Ok(())
}

// ── Questions ─────────────────────────────────────

fn choose<T: std::fmt::Display>(question: &str, default: usize, items: &[T]) -> Result<usize> {
    Ok(Select::with_theme(&ColorfulTheme::default())
        .with_prompt(question)
        .default(default)
        .items(items)
        .interact()?)
}

fn confirm(question: &str) -> Result<bool> {
    Ok(Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt(question)
        .default(true)
        .interact()?)
}

/// `None` if the user wants to go back.
fn ask(question: &str, default: String) -> Result<Option<String>> {
    let answer: String = Input::with_theme(&ColorfulTheme::default())
        .with_prompt(format!("{question} (type 'back' to cancel)"))
        .default(default)
        .allow_empty(true)
        .interact_text()?;
    let answer = answer.trim();
    Ok((!answer.eq_ignore_ascii_case("back")).then(|| answer.to_string()))
}

/// `None` if the user wants to go back, `Some(None)` to clear the value.
fn ask_number(question: &str, current: Option<usize>) -> Result<Option<Option<usize>>> {
    let current = current.map(|n| n.to_string()).unwrap_or_default();
    let question = format!("{question}, 0 for the default");
    let Some(answer) = ask(&question, current)? else {
        return Ok(None);
    };
    match answer.parse() {
        Ok(0) => Ok(Some(None)),
        Ok(n) => Ok(Some(Some(n))),
        Err(_) if answer.is_empty() => Ok(Some(None)),
        Err(_) => {
            println!("'{answer}' is not a number; nothing was changed.");
            Ok(None)
        }
    }
}

fn ask_secret(question: &str) -> Result<Option<String>> {
    let secret = Password::with_theme(&ColorfulTheme::default())
        .with_prompt(format!("{question} (Enter to skip)"))
        .allow_empty_password(true)
        .interact()?;
    let secret = secret.trim();
    Ok((!secret.is_empty()).then(|| secret.to_string()))
}

// ── Menu entries ──────────────────────────────────

fn edit_provider(config: &mut AppConfig) -> Result<()> {
    let Ok(mut provider) = config.get_active_provider() else {
        println!("No active provider configured yet.");
        return Ok(());
    };
    let Some(base_url) = ask("Base URL", provider.base_url.clone())? else {
        return Ok(());
    };
    let keep = provider.api_key.is_some() && confirm("Keep existing API Key?")?;
    if !keep {
        provider.api_key = ask_secret("API Key")?;
    }
    let Some(model) = ask("Model Name", config.active_model.clone())? else {
        return Ok(());
    };
    provider.base_url = base_url;
    use_provider(config, provider, model)
}

fn add_provider(config: &mut AppConfig) -> Result<()> {
    let mut names: Vec<&str> = PROVIDER_TEMPLATES.iter().map(|t| t.0).collect();
    names.push(BACK);
    let choice = choose("Choose a Provider Template", 0, &names)?;
    let Some((name, url, needs_key, model, format)) = PROVIDER_TEMPLATES.get(choice) else {
        return Ok(());
    };
    let saved = config.providers.iter().find(|p| p.name == *name).cloned();
    let (url, model) = match &saved {
        Some(saved) => (saved.base_url.clone(), config.active_model.clone()),
        None => (url.to_string(), model.to_string()),
    };
    let Some(base_url) = ask("Base URL", url)? else {
        return Ok(());
    };
    let saved_key = saved.and_then(|p| p.api_key);
    let api_key = choose_key(name, *needs_key, saved_key)?;
    let Some(model) = ask("Model Name", model)? else {
        return Ok(());
    };
    let provider = Provider {
        name: name.to_string(),
        base_url,
        api_key,
        api_format: format.clone(),
    };
    use_provider(config, provider, model)
}

fn choose_key(provider: &str, needed: bool, saved: Option<String>) -> Result<Option<String>> {
    if needed {
        let variable = match provider {
            "OpenAI" => Some("OPENAI_API_KEY"),
            "OpenRouter" => Some("OPENROUTER_API_KEY"),
            "DeepSeek" => Some("DEEPSEEK_API_KEY"),
            "Groq" => Some("GROQ_API_KEY"),
            "Gemini" => Some("GEMINI_API_KEY"),
            "Ollama Cloud" => Some("OLLAMA_API_KEY"),
            _ => None,
        };
        if let Some(variable) = variable
            && let Ok(key) = std::env::var(variable)
            && !key.trim().is_empty()
            && confirm(&format!("Detected API key in env ({variable}). Use it?"))?
        {
            return Ok(Some(key));
        }
    }
    if saved.is_some() && confirm("Reuse existing API key for this provider?")? {
        return Ok(saved);
    }
    ask_secret(&format!("API Key for {provider}"))
}

fn use_provider(config: &mut AppConfig, provider: Provider, model: String) -> Result<()> {
    config.active_provider = provider.name.clone();
    config.active_model = model;
    config.providers.retain(|p| p.name != provider.name);
    config.providers.push(provider.clone());
    save(config)?;
    check_connection(provider);
    Ok(())
}

fn choose_sandbox(config: &mut AppConfig) -> Result<()> {
    use SandboxMode::{Docker, Local, Wasm, Worktree};
    let modes = [Local, Docker, Wasm, Worktree];
    let current = modes.iter().position(|m| *m == config.sandbox_mode);
    let names = ["local", "docker", "wasm", "worktree", BACK];
    let choice = choose("Where should commands run?", current.unwrap_or(0), &names)?;
    if let Some(mode) = modes.get(choice) {
        config.sandbox_mode = *mode;
        save(config)?;
    }
    Ok(())
}

fn choose_thinking(config: &mut AppConfig) -> Result<()> {
    let levels = [
        "off",
        "low",
        "medium",
        "high",
        "Custom (enter budget)",
        BACK,
    ];
    let current = config.thinking_level.as_deref().unwrap_or("off");
    let default = levels[..4].iter().position(|l| *l == current).unwrap_or(4);
    let level = match choose("How much should the model reason?", default, &levels)? {
        choice @ 0..4 => levels[choice].to_string(),
        4 => match ask_number("Tokens for reasoning", current.parse().ok())? {
            Some(Some(tokens)) => tokens.to_string(),
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    config.thinking_level = Some(level);
    save(config)
}

fn configure_telemetry(config: &mut AppConfig) -> Result<()> {
    let telemetry = TelemetryManager::global();
    let toggle = if config.enable_telemetry {
        "Turn off"
    } else {
        "Turn on"
    };
    let token = config.logfire_token.as_deref();
    let token = token.map_or("not set".to_string(), mask);
    let menu = [
        toggle.to_string(),
        format!("Change the Logfire token (currently: {token})"),
        BACK.to_string(),
    ];
    match choose("Logfire Observability & Tracing", 0, &menu)? {
        0 if config.enable_telemetry => config.enable_telemetry = false,
        0 => {
            if config.logfire_token.is_none() {
                config.logfire_token = ask_secret("Logfire write token")?;
            }
            config.enable_telemetry = config.logfire_token.is_some();
        }
        1 => {
            config.logfire_token = ask_secret("New Logfire write token, or empty to remove it")?;
            config.enable_telemetry &= config.logfire_token.is_some();
        }
        _ => return Ok(()),
    }
    if let Some(telemetry) = telemetry {
        let _ = match &config.logfire_token {
            Some(token) if config.enable_telemetry => telemetry.enable(token),
            _ => telemetry.disable(),
        };
    }
    save(config)
}

/// Warn if the provider does not answer. Runs in its own thread because the menu blocks, and
/// may itself be running inside the async runtime.
fn check_connection(provider: Provider) {
    let name = provider.name.clone();
    let url = provider.base_url.clone();
    let answered = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let client = reqwest::Client::new();
        Some(runtime.block_on(check_provider_health(&client, &provider)))
    })
    .join();
    if !matches!(answered, Ok(Some(false))) {
        return;
    }
    println!("\n  ⚠️  {url} does not answer, or refused the API key.");
    match name.as_str() {
        "Ollama Cloud" => println!("     Create a key in your account settings on ollama.com."),
        "Ollama (Local)" => println!(
            "     Is Ollama running? Inside a container, 'localhost' is the container itself: use\n     \
             http://172.17.0.1:11434 on Linux, http://host.docker.internal:11434 elsewhere."
        ),
        _ => {}
    }
}
