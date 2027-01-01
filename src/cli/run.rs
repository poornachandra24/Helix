//! `helix run`: one goal without a conversation.

use anyhow::Result;
use console::style;
use std::io::Write;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::helpers::{env_flag, set_auto_approve};
use super::session::{Prepared, prepare};
use crate::config::{self, ApiFormat, AppConfig, Provider};
use crate::core::persistence::Session;
use crate::core::progress::Progress;
use crate::core::prompt::Surface;

#[derive(clap::Args, Debug)]
pub struct RunOptions {
    /// The goal or instruction to execute
    pub goal: String,

    /// Automatically approve tool execution without interactive confirmation prompts
    #[arg(short = 'y', long = "yes", alias = "non-interactive")]
    pub yes: bool,

    /// Model to use for this execution
    #[arg(short, long)]
    pub model: Option<String>,

    /// Provider name or endpoint to use
    #[arg(short, long)]
    pub provider: Option<String>,

    /// API key override
    #[arg(long)]
    pub api_key: Option<String>,

    /// Base URL override
    #[arg(long)]
    pub api_base: Option<String>,

    /// Disable local ONNX semantic memory and embeddings (lean benchmark mode)
    #[arg(long)]
    pub no_memory: bool,

    /// Disable secondary LLM self-reflection calls to minimize harness tax
    #[arg(long)]
    pub no_reflection: bool,

    /// Do not run the project's tests after code changes
    #[arg(long)]
    pub no_verify: bool,

    /// Split the goal among parallel subagents
    #[arg(long)]
    pub swarm: bool,

    /// Maximum agent tool loop iterations (default: 30, 0 for unlimited)
    #[arg(long, default_value_t = DEFAULT_STEPS)]
    pub max_iterations: usize,

    /// Reasoning effort / thinking level (off, low, medium, high, or budget in tokens)
    #[arg(long = "thinking", alias = "reasoning-effort")]
    pub thinking: Option<String>,

    /// Context window size override in tokens
    #[arg(long)]
    pub context_window: Option<usize>,

    /// Response headroom / max output token reservation
    #[arg(long = "response-headroom", alias = "max-tokens")]
    pub response_headroom: Option<usize>,

    /// Image file path or URL to attach to the initial prompt (repeatable)
    #[arg(long = "image", value_name = "PATH")]
    pub images: Vec<String>,

    /// Path to export execution trajectory JSON (for Harbor / evaluation leaderboards)
    #[arg(long)]
    pub output_trajectory: Option<String>,

    /// Enable Logfire OpenTelemetry tracing for this run
    #[arg(long, alias = "logfire")]
    pub trace: bool,
}

impl RunOptions {
    /// Options given on the command line take precedence over the saved configuration.
    fn apply_to(&self, config: &mut AppConfig) {
        if let Some(model) = &self.model {
            config.active_model = model.clone();
        }
        if let Some(provider) = &self.provider {
            config.active_provider = provider.clone();
        }
        if let Some(level) = &self.thinking {
            config.thinking_level = Some(level.clone());
        }
        config.context_window_override = self.context_window.or(config.context_window_override);
        config.response_headroom = self.response_headroom.or(config.response_headroom);
        if self.api_key.is_none() && self.api_base.is_none() {
            return;
        }
        let name = config.active_provider.clone();
        let known = config.providers.iter().position(|p| p.name == name);
        let index = known.unwrap_or_else(|| {
            config.providers.push(Provider {
                name,
                base_url: "https://api.openai.com/v1".to_string(),
                api_key: None,
                api_format: ApiFormat::OpenAiCompatible,
            });
            config.providers.len() - 1
        });
        let provider = &mut config.providers[index];
        if let Some(key) = &self.api_key {
            provider.api_key = Some(key.clone());
        }
        if let Some(url) = &self.api_base {
            provider.base_url = url.clone();
        }
    }

    fn steps(&self) -> usize {
        let from_env = || std::env::var("HELIX_MAX_ITERATIONS").ok()?.parse().ok();
        match self.max_iterations {
            DEFAULT_STEPS => from_env().unwrap_or(DEFAULT_STEPS),
            steps => steps,
        }
    }
}

const DEFAULT_STEPS: usize = 30;

/// Run one goal. Returns whether it succeeded; the reason for a failure has been printed.
pub async fn run_single(mut config: AppConfig, options: &RunOptions) -> Result<bool> {
    options.apply_to(&mut config);
    if options.yes {
        set_auto_approve(true);
    }
    let with_memory = !options.no_memory && !env_flag("HELIX_NO_MEMORY");
    let Prepared {
        engine,
        sandbox,
        system_prompt,
        mcp: _mcp, // its servers run until this is dropped
        ..
    } = prepare(&config, Surface::Headless, Session::new(None)?, with_memory).await?;
    let mut engine = engine
        .with_headless(true)
        .with_reflection(!options.no_reflection && !env_flag("HELIX_NO_REFLECTION"))
        .with_max_iterations(options.steps());
    engine.run_tests = !options.no_verify;

    println!("🚀 Running: {}\n", style(&options.goal).bold());
    let (tx, rx) = unbounded_channel();
    let printer = tokio::spawn(print_progress(rx));
    sandbox.set_mode(config.sandbox_mode);

    let mut goal = options.goal.clone();
    if options.swarm {
        goal.push_str(crate::tools::swarm::REQUEST);
    }
    let started = std::time::Instant::now();
    let mut result = tokio::select! {
        res = engine.run_turn_with_images(&system_prompt, &goal, &options.images, Some(tx)) => {
            printer.await.ok();
            res
        }
        _ = tokio::signal::ctrl_c() => {
            printer.abort();
            Err(anyhow::anyhow!("Execution cancelled by user"))
        }
    };
    let finished = sandbox.finish_turn(result.is_ok()).await;
    match &result {
        Ok(_) => println!("\n\n{}", style("✔ Done.").green().bold()),
        Err(e) => println!("\n{}", style(format!("✘ {e:#}")).red()),
    }
    match finished {
        Ok(Some(message)) => println!("{message}"),
        Ok(None) => {}
        Err(e) => {
            println!("{}", style(format!("✘ {e:#}")).red());
            if result.is_ok() {
                result = Err(e);
            }
        }
    }

    if let Some(path) = &options.output_trajectory {
        let traj_json = serde_json::json!({
            "goal": options.goal,
            "model": config.active_model,
            "provider": config.active_provider,
            "success": result.is_ok(),
            "error": result.as_ref().err().map(|e| e.to_string()),
            "duration_ms": started.elapsed().as_millis() as u64,
            "steps": engine.last_turn.steps,
            "tool_calls": engine.last_turn.tool_calls,
            "tools": engine.last_turn.tools,
            "usage": engine.usage(), // also complete when the turn was cancelled
            "changed_files": engine.last_turn.changed,
            "verification": engine.last_turn.verification.label(),
            "messages_count": engine.global_messages.len(),
            "history": engine.global_messages
        });
        let content = serde_json::to_string_pretty(&traj_json)?;
        match config::write_private(std::path::Path::new(path), content.as_bytes()) {
            Ok(()) => println!("Trajectory exported to: {path}"),
            Err(e) => eprintln!("⚠️  Could not write trajectory to {path}: {e}"),
        }
    }

    if let Some(telemetry) = crate::core::TelemetryManager::global() {
        telemetry.flush().await;
    }

    Ok(result.is_ok())
}

/// Spinner updates and reasoning are for the interactive display only.
async fn print_progress(mut progress: UnboundedReceiver<Progress>) {
    while let Some(report) = progress.recv().await {
        match report {
            Progress::Text(text) => print!("{text}"),
            Progress::Note(text) => println!("{text}"),
            Progress::Restart => println!(),
            Progress::Reasoning(_) | Progress::Status(_) | Progress::Busy | Progress::Idle => {}
        }
        std::io::stdout().flush().ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        run: RunOptions,
    }

    fn applied(args: &[&str]) -> AppConfig {
        let cli = Cli::parse_from([&["helix", "goal"], args].concat());
        let mut config = AppConfig::default();
        cli.run.apply_to(&mut config);
        config
    }

    #[test]
    fn options_take_precedence_over_the_configuration() {
        let config = applied(&["--model", "m", "--thinking", "low"]);
        assert_eq!(config.active_model, "m");
        assert_eq!(config.thinking_level.as_deref(), Some("low"));
        assert_eq!(
            config.response_headroom,
            AppConfig::default().response_headroom
        );
        assert!(config.providers.is_empty());
    }

    #[test]
    fn a_provider_can_be_given_entirely_by_options() {
        let config = applied(&["-p", "mine", "--api-key", "k", "--api-base", "http://h/v1"]);
        let provider = config.get_active_provider().unwrap();
        assert_eq!(provider.base_url, "http://h/v1");
        assert_eq!(provider.api_key.as_deref(), Some("k"));
        let config = applied(&["-p", "mine", "--api-key", "k"]);
        assert_eq!(config.providers[0].base_url, "https://api.openai.com/v1");
    }
}
