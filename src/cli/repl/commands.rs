//! What the slash commands do.

use anyhow::{Result, bail};
use console::style;
use std::io::Write;
use std::sync::Arc;

use super::Repl;
use super::completion::{Completion, print_help, split_provider, suggest_commands};
use super::display::{entry, fail, heading, note, ok};
use super::save_session_summary;
use crate::cli::helpers::{
    build_context, build_model, is_auto_approve, is_autonomous, set_auto_approve,
};
use crate::config;
use crate::core::context;
use crate::core::persistence;
use crate::core::prompt::{self, Surface};
use crate::core::telemetry::TelemetryManager;
use crate::memory::HelixMemoryEngine;
use crate::tools::Tool;
use crate::tools::policy;
use crate::tools::swarm::SwarmTool;

impl Repl {
    pub async fn run_command(&mut self, line: &str, completion: &Completion) {
        let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let arg = arg.trim();
        let result = match (name, arg) {
            ("/exit" | "/quit", "") => self.quit().await,
            ("/help", "") => {
                print_help();
                Ok(())
            }
            ("/status", "") => {
                self.print_status();
                Ok(())
            }
            ("/mcp", _) => {
                self.mcp.print();
                Ok(())
            }
            ("/ontology", _) => {
                self.ontology(arg);
                Ok(())
            }
            ("/clear", "") => {
                self.clear();
                Ok(())
            }
            ("/forget" | "/purge", "") => self.forget_last_turn(),
            ("/undo", "") => self.undo(),
            ("/verify", "") => self.verify().await,
            ("/swarm", _) => {
                println!("  Usage: /swarm <goal>   splits a large task among parallel agents");
                Ok(())
            }
            ("/permissions", "") => {
                print_permissions();
                Ok(())
            }
            ("/permissions", "clear") => {
                policy::clear_session_grants();
                ok("Approvals given this session were dropped.");
                Ok(())
            }
            ("/memory" | "/memories", _) => self.memory(arg),
            ("/clear_memory" | "/clear_memories", "") => self.memory("--clear"),
            ("/config", "") => self.configure().await,
            ("/providers", "") => {
                self.print_providers();
                Ok(())
            }
            ("/use", _) => self.switch_model(arg).await,
            ("/sessions", "") => print_sessions(15),
            ("/resume", "") => print_sessions(3),
            ("/resume", id) => {
                self.resume(id);
                Ok(())
            }
            ("/thinking", _) => self.thinking(arg),
            ("/auto", _) => auto(arg),
            ("/telemetry" | "/trace" | "/tracing", _) => self.telemetry(arg),
            _ => {
                self.explain_unknown(line, completion);
                Ok(())
            }
        };
        if let Err(e) = result {
            fail(&format!("{e:#}"));
        }
    }

    fn explain_unknown(&self, line: &str, completion: &Completion) {
        if line != "/" {
            fail(&format!("Unknown or incomplete command: {line}"));
        }
        let mut similar = completion.suggest(line, &self.config);
        if similar.is_empty() {
            similar = suggest_commands("/");
        }
        heading("COMMANDS");
        for (name, meaning) in similar {
            entry(&name, &meaning);
        }
    }

    /// Empty the conversation. What was said is summarized for the memory in the background.
    fn clear(&mut self) {
        let messages = std::mem::take(&mut self.engine.global_messages);
        let session_id = self.engine.session.id.clone();
        let config = self.config.clone();
        let with_memory = self.engine.memory.is_some();
        tokio::spawn(async move {
            let model = build_model(&config);
            let mut memory = config::get_data_dir()
                .ok()
                .filter(|_| with_memory)
                .and_then(|dir| HelixMemoryEngine::new(&dir.join("memory")).ok());
            let saved =
                save_session_summary(model.as_ref(), memory.as_mut(), &messages, &session_id).await;
            if let Err(e) = saved {
                tracing::warn!("Could not save a session summary: {e:#}");
            }
        });
        ok("Context cleared.");
    }

    fn forget_last_turn(&mut self) -> Result<()> {
        let messages = &mut self.engine.global_messages;
        let last = messages
            .iter()
            .rposition(|m| context::user_input(m).is_some());
        if let Some(start) = last {
            messages.truncate(start);
        }
        self.engine.session.forget_last_turn()?;
        let workspace = self.workspace.to_string_lossy();
        let in_memory = match self.engine.memory.as_mut() {
            Some(memory) => memory.delete_last_memory(&workspace)?,
            None => false,
        };
        ok(if in_memory {
            "Last turn removed from the conversation, the session file and the memory."
        } else {
            "Last turn removed from the conversation and the session file."
        });
        Ok(())
    }

    fn undo(&mut self) -> Result<()> {
        let Some(checkpoints) = self.engine.checkpoints.as_mut() else {
            bail!("/undo needs a git repository.");
        };
        let Some(report) = checkpoints.undo()? else {
            note("Nothing to undo in this session.");
            return Ok(());
        };
        let count = report.restored.len();
        ok(&format!(
            "Restored {count} file(s) changed by: {}",
            report.label
        ));
        for path in &report.restored {
            println!("    {path}");
        }
        for path in &report.skipped {
            let text = format!(
                "{path} (left alone: it changed again since, or is a repository of its own)"
            );
            println!("    {}", style(text).yellow());
        }
        if let Some(first) = report.restored.first() {
            note("This includes changes you made yourself while the turn was running.");
            let tree: String = report.undone.chars().take(12).collect();
            note(&format!(
                "To see an undone version: git show {tree}:{first}"
            ));
        }
        // Otherwise the model would go on believing its edits are in place.
        self.engine.global_messages.push(serde_json::json!({
            "role": "user",
            "_note": true,
            "content": format!(
                "[Note] The user undid your last changes to: {}. Read these files again before editing them.",
                report.restored.join(", ")
            ),
        }));
        Ok(())
    }

    async fn verify(&mut self) -> Result<()> {
        note("Running the project's tests...");
        let result = self.engine.verify_now().await;
        // In worktree mode the tests ran in a copy. The next turn must start from the files as they
        // are then.
        if let Some(message) = self.sandbox.finish_turn(true).await? {
            note(&message);
        }
        let result = result?;
        if result.passed {
            ok(&format!("passed: {}", result.command));
        } else {
            fail(&format!("failed: {}", result.command));
            println!("\n{}\n", result.output);
            note("Ask Helix to fix this to continue.");
        }
        Ok(())
    }

    fn memory(&mut self, arg: &str) -> Result<()> {
        let workspace = self.workspace.to_string_lossy();
        let Some(memory) = self.engine.memory.as_mut() else {
            bail!("Memory is off in this session.");
        };
        match arg {
            "--clear" => {
                memory.clear_workspace(&workspace)?;
                ok("Workspace memory cleared successfully.");
            }
            "" => {
                heading("RECENT MEMORIES OF THIS WORKSPACE");
                let recent = memory.recent(&workspace, 5)?;
                if recent.is_empty() {
                    println!("  No memories recorded yet.");
                }
                for (text, time) in recent {
                    let text = text.replace('\n', " ↵ ");
                    println!("  {} [{}]", style(text).cyan(), style(time).dim());
                }
            }
            query => {
                let found = memory.search(query, &workspace, 5)?;
                if found.is_empty() {
                    println!("  No matches found.");
                }
                for m in found {
                    let text = m.text.replace('\n', " ↵ ");
                    let file = m.file_path.map(|p| format!(" (file: {p})"));
                    println!(
                        "  {}{} [similarity: {:.2}]",
                        style(text).cyan(),
                        file.unwrap_or_default(),
                        m.score
                    );
                }
            }
        }
        Ok(())
    }

    async fn configure(&mut self) -> Result<()> {
        // The setup reads lines itself, without bracketed paste.
        print!("\x1b[?2004l");
        let chosen = config::interactive_setup(Some(self.config.clone()));
        print!("\x1b[?2004h");
        let _ = std::io::stdout().flush();
        let Ok(config) = chosen else {
            note("Configuration cancelled.");
            return Ok(());
        };
        self.config = config;
        policy::set_config_rules(self.config.permissions.clone());
        self.system_prompt =
            prompt::build(Surface::Terminal, self.config.sandbox_mode, &self.workspace);
        self.apply_config().await;
        Ok(())
    }

    fn print_providers(&self) {
        heading("PROVIDERS");
        for provider in &self.config.providers {
            let mark = if provider.name == self.config.active_provider {
                " ◀ active"
            } else {
                ""
            };
            println!("  {}{}", style(provider).cyan(), style(mark).green().bold());
        }
    }

    /// `/use <provider> [model]`, or `/use <model>` for the current provider.
    async fn switch_model(&mut self, arg: &str) -> Result<()> {
        if arg.is_empty() {
            bail!("Usage: /use <provider> [model] OR /use <model>");
        }
        let (provider, model) = match split_provider(arg, &self.config) {
            (Some(provider), model) => (provider, model),
            (None, _) => (self.config.active_provider.clone(), Some(arg)),
        };
        config::switch_provider(&mut self.config, &provider, model)?;
        self.apply_config().await;
        Ok(())
    }

    /// Subagents use the same provider and model as the conversation.
    fn update_swarm(&mut self) {
        let swarm: Arc<dyn Tool> =
            Arc::new(SwarmTool::new(self.config.clone(), self.sandbox.clone()));
        // The registry is rebuilt from `core_tools` whenever a skill or tool is loaded.
        let name = swarm.name().to_string();
        self.engine.core_tools.insert(name, swarm.clone());
        Arc::make_mut(&mut self.engine.tools).register_arc(swarm);
    }

    async fn apply_config(&mut self) {
        self.sandbox.set_mode(self.config.sandbox_mode);
        self.update_swarm();
        let tools = self.engine.tools.descriptors();
        let context = build_context(
            &self.config,
            &self.system_prompt,
            &tools,
            &self.lookup_client,
        )
        .await;
        self.engine.update_model(build_model(&self.config), context);
        let (provider, model) = (&self.config.active_provider, &self.config.active_model);
        ok(&format!("Switched to {provider} / {model}"));
    }

    fn thinking(&mut self, arg: &str) -> Result<()> {
        if arg.is_empty() {
            let level = self.config.thinking_level.as_deref().unwrap_or("default");
            heading("REASONING EFFORT");
            println!("  Current thinking level: {}", style(level).green().bold());
            println!("\n  Usage: /thinking <level>");
            entry("low, medium, high", "how much the model should reason");
            entry(
                "<number> (e.g. 2048)",
                "at most this many tokens of reasoning",
            );
            entry("off", "answer directly, which is faster and cheaper");
            return Ok(());
        }
        let level = match arg.to_lowercase().as_str() {
            "off" | "disabled" => "off".to_string(),
            level @ ("low" | "medium" | "high") => level.to_string(),
            tokens if tokens.parse::<u64>().is_ok() => tokens.to_string(),
            _ => bail!("Invalid level. Allowed: low, medium, high, off, or a number of tokens"),
        };
        self.config.thinking_level = Some(level.clone());
        self.engine.model.set_thinking_level(Some(level.clone()));
        self.update_swarm();
        self.config.save()?;
        ok(&format!("Thinking level set to: {level}"));
        Ok(())
    }

    fn telemetry(&mut self, arg: &str) -> Result<()> {
        let telemetry = TelemetryManager::global();
        let (command, rest) = arg.split_once(' ').unwrap_or((arg, ""));
        match command {
            "on" | "enable" => {
                let saved = self.config.logfire_token.clone();
                let known = saved.or_else(|| std::env::var("LOGFIRE_TOKEN").ok());
                let token = match known {
                    Some(token) => token,
                    None => {
                        let token = ask("Enter your Logfire token (or press Enter to cancel): ");
                        if token.is_empty() {
                            bail!("Telemetry stays off: it needs a token.");
                        }
                        self.config.logfire_token = Some(token.clone());
                        token
                    }
                };
                if let Some(telemetry) = telemetry {
                    telemetry.enable(&token)?;
                }
                self.config.enable_telemetry = true;
                self.config.save()?;
                ok("Telemetry enabled. Traces are sent to Logfire.");
            }
            "off" | "disable" => {
                if let Some(telemetry) = telemetry {
                    telemetry.disable()?;
                }
                self.config.enable_telemetry = false;
                self.config.save()?;
                ok("Telemetry disabled.");
            }
            "token" => {
                let token = match rest.trim() {
                    "" => ask("Enter new Logfire token: "),
                    token => token.to_string(),
                };
                if token.is_empty() {
                    note("Token unchanged.");
                    return Ok(());
                }
                if self.config.enable_telemetry
                    && let Some(telemetry) = telemetry
                {
                    telemetry.enable(&token)?;
                }
                self.config.logfire_token = Some(token);
                self.config.save()?;
                ok("Logfire token updated.");
            }
            _ => {
                let on = telemetry.map_or(self.config.enable_telemetry, |t| t.is_enabled());
                let token = match &self.config.logfire_token {
                    Some(token) => format!("saved ({})", config::mask(token)),
                    None if std::env::var("LOGFIRE_TOKEN").is_ok() => {
                        "from env LOGFIRE_TOKEN".to_string()
                    }
                    None => "not set".to_string(),
                };
                heading("TELEMETRY");
                let state = if on { "Enabled" } else { "Disabled" };
                super::display::row("Traces to Logfire", state);
                super::display::row("Logfire token", token);
                println!();
                entry("/telemetry on", "asks for a token if there is none");
                entry("/telemetry off", "");
                entry("/telemetry token <token>", "save another token");
            }
        }
        Ok(())
    }
}

fn ask(question: &str) -> String {
    print!("  {question}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_string()
}

fn print_sessions(count: usize) -> Result<()> {
    let sessions = persistence::list_sessions()?;
    if sessions.is_empty() {
        println!("  No saved sessions.");
        return Ok(());
    }
    heading("SESSIONS, NEWEST FIRST");
    for session in sessions.iter().take(count) {
        println!(
            "  {:38} {}  {} events",
            style(&session.id).cyan(),
            session.modified_at.format("%Y-%m-%d %H:%M"),
            session.event_count()
        );
    }
    println!("\n  Use {} to load one.", style("/resume <id>").yellow());
    Ok(())
}

fn print_permissions() {
    let rules = policy::config_rules();
    let grants = policy::session_grants();
    heading("PERMISSIONS");
    for (title, list) in [
        ("Always denied (config.toml)", &rules.deny),
        ("Always allowed (config.toml)", &rules.allow),
        ("Allowed for this session", &grants),
    ] {
        println!("  {}", style(title).bold());
        if list.is_empty() {
            println!("    {}", style("none").dim());
        }
        for rule in list {
            println!("    {rule}");
        }
    }
    let exception = if is_autonomous() {
        ", but autonomous mode is ON, so nothing asks"
    } else {
        ""
    };
    println!("\n  Everything else that changes something asks first{exception}.");
}

fn auto(arg: &str) -> Result<()> {
    let on = match arg.to_lowercase().as_str() {
        "on" | "enable" | "true" => true,
        "off" | "disable" | "false" => false,
        "toggle" => !is_auto_approve(),
        "" | "status" => {
            let mode = if is_auto_approve() {
                "Autonomous: tools run without asking"
            } else {
                "Interactive: asks before changing something"
            };
            heading("EXECUTION MODE");
            println!("  {mode}\n");
            entry("/auto on | off | toggle", "");
            return Ok(());
        }
        _ => bail!("Usage: /auto [on|off|toggle|status]"),
    };
    set_auto_approve(on);
    if on {
        println!(
            "  {} Autonomous execution {}. Tools run without asking.",
            style("⚡").yellow().bold(),
            style("ENABLED").yellow().bold()
        );
    } else {
        ok("Autonomous execution DISABLED. Tools that change something ask first.");
    }
    Ok(())
}
