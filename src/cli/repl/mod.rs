//! The interactive terminal: reads a request or a command, runs it, and repeats.

mod commands;
mod completion;
mod display;
mod mcp;
mod ontology;
mod printer;
mod status;

use anyhow::Result;
use chrono::{DateTime, Local};
use console::style;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use super::editor::{Editor, Input};
use super::helpers::{env_flag, is_auto_approve, print_banner};
use super::session::{Prepared, prepare};
use super::steer::Steering;
use crate::config::{self, AppConfig};
use crate::core::checkpoint::Checkpoints;
use crate::core::context::{self, TokenEstimator};
use crate::core::engine::Engine;
use crate::core::metrics::MetricsCollector;
use crate::core::persistence::{self, Session, SessionMeta};
use crate::core::prompt::Surface;
use crate::memory::HelixMemoryEngine;
use crate::model::ModelAdapter;
use crate::tools::sandbox::SharedSandbox;

use completion::Completion;
use display::{Speaker, fail, note, ok};

struct Repl {
    config: AppConfig,
    engine: Engine,
    sandbox: SharedSandbox,
    system_prompt: String,
    workspace: PathBuf,
    lookup_client: reqwest::Client,
    mcp: mcp::Servers,
    started: DateTime<Local>,
}

pub async fn run_repl(config: AppConfig, resume_id: Option<String>) -> Result<()> {
    let completion = Completion::new(&config);
    let mut repl = Repl::start(config, resume_id).await?;
    let mut editor = Editor::new(repl.earlier_requests());
    // Messages typed during a turn that ended before the model could read them.
    let mut waiting = VecDeque::<String>::new();

    loop {
        let prompt = repl.prompt();
        println!();
        let line = if let Some(text) = waiting.pop_front() {
            editor.remember(&text);
            text
        } else {
            let suggest = |typed: &str| completion.suggest(typed, &repl.config);
            match editor.read(&prompt, suggest).await {
                Ok(Input::Text(text)) => text,
                Ok(Input::Exit) | Err(_) => repl.quit().await,
            }
        };

        let request = if let Some(goal) = line.strip_prefix("/swarm ") {
            format!("{}{}", goal.trim(), crate::tools::swarm::REQUEST)
        } else if is_command(&line) {
            println!("{prompt}{line}");
            repl.run_command(&line, &completion).await;
            continue;
        } else {
            match line.as_str() {
                "" => continue,
                "exit" | "quit" => repl.quit().await,
                _ => line.clone(),
            }
        };
        display::message(Speaker::User, &line);
        editor.refresh_files();
        waiting.extend(repl.turn(&request, &mut editor).await);
        repl.mcp.reload_if_changed(&repl.engine).await;
    }
}

/// A path such as `/home/me/x` is not a command.
fn is_command(line: &str) -> bool {
    let first = line.split_whitespace().next().unwrap_or("");
    first
        .strip_prefix('/')
        .is_some_and(|name| !name.contains('/'))
}

impl Repl {
    async fn start(config: AppConfig, resume_id: Option<String>) -> Result<Self> {
        let started = Local::now();
        let session = Session::new(resume_id.as_deref())?;
        let with_memory = !env_flag("HELIX_NO_MEMORY");
        let Prepared {
            mut engine,
            sandbox,
            system_prompt,
            workspace,
            lookup_client,
            mcp,
            skills,
            mcp_tools,
        } = prepare(&config, Surface::Terminal, session, with_memory).await?;
        if let Some(memory) = &engine.memory {
            memory.prepare(&workspace.to_string_lossy());
        }
        engine.checkpoints = Checkpoints::new(&workspace);
        engine.metrics = Some(MetricsCollector::new(&engine.session.id));

        let mut repl = Self {
            config,
            engine,
            sandbox,
            system_prompt,
            workspace,
            lookup_client,
            mcp: mcp::Servers::new(mcp),
            started,
        };
        if let Some(id) = resume_id {
            repl.resume(&id);
        }
        let memories = repl.engine.memory.as_ref().map_or(0, |m| m.size());
        let window = repl.engine.context.budget.model_window;
        print_banner(&repl.config, memories, window, &skills, &mcp_tools);
        Ok(repl)
    }

    fn earlier_requests(&self) -> Vec<String> {
        self.engine
            .global_messages
            .iter()
            .filter_map(context::user_input)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .collect()
    }

    fn prompt(&self) -> String {
        let percent = self.context_use().percent();
        let used = style(format!("{percent:.1}%"));
        let used = match percent {
            p if p > 85.0 => used.red().bold(),
            p if p > 70.0 => used.yellow().bold(),
            _ => used.color256(150),
        };
        let auto = if is_auto_approve() {
            format!(" {}", style("[auto]").yellow().bold())
        } else {
            String::new()
        };
        format!(
            "{} {}{auto} {} {} ",
            style("◆").cyan(),
            style("helix").white().bold(),
            style(format!("(ctx: {used})")).dim(),
            style("›").blue().bold()
        )
    }

    fn context_use(&self) -> ContextUse {
        let budget = &self.engine.context.budget;
        let messages = self.engine.global_messages.iter();
        ContextUse {
            messages: messages.map(TokenEstimator::estimate_message).sum(),
            fixed: budget.system_prompt_tokens + budget.tool_descriptor_tokens,
            window: budget.model_window,
        }
    }

    /// Run one request. Returns messages that the model did not get to read.
    async fn turn(&mut self, request: &str, editor: &mut Editor) -> Vec<String> {
        let (steering, listener) = Steering::start();
        self.engine.inbox = Some(inbox(steering.clone()));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let printer = tokio::spawn(printer::show_turn(rx, steering.clone()));
        self.sandbox.set_mode(self.config.sandbox_mode);

        let started = std::time::Instant::now();
        let stopped = async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = steering.stopped() => {}
            }
        };
        let succeeded = tokio::select! {
            result = self.engine.run_turn(&self.system_prompt, request, Some(tx)) => {
                printer.await.ok(); // it still has output to show
                match &result {
                    Err(e) if e.to_string().starts_with("The user denied") => {
                        println!("\n  {}", style("Stopped. Nothing further was done.").yellow());
                    }
                    Err(e) => println!("\n  {}", style(format!("✘ {e:#}")).red()),
                    Ok(_) => {}
                }
                result.is_ok()
            }
            () = stopped => {
                printer.abort();
                println!("\n{}", style("  Stopped by you.").red().bold());
                false
            }
        };
        drop(listener);
        self.engine.inbox = None;

        let (mut unread, draft) = steering.leftovers();
        if succeeded {
            editor.draft = draft;
        } else {
            // Do not start something new after an error or a stop; let the user decide.
            unread.push(draft);
            unread.retain(|text| !text.is_empty());
            editor.draft = std::mem::take(&mut unread).join("\n");
        }
        self.finish_turn(succeeded, started.elapsed().as_secs())
            .await;
        unread
    }

    /// Keep or discard what the turn changed, and sum it up.
    async fn finish_turn(&mut self, succeeded: bool, seconds: u64) {
        match self.sandbox.finish_turn(succeeded).await {
            Ok(Some(message)) => note(&message),
            Ok(None) => {}
            Err(e) => println!("  {}", style(format!("✘ {e:#}")).red()),
        }
        if let Some(checkpoints) = self.engine.checkpoints.as_mut() {
            match checkpoints.finish() {
                Ok(changed) if !changed.is_empty() => note(&format!(
                    "Changed: {} file(s) (/undo to restore)",
                    changed.len()
                )),
                Ok(_) => {}
                Err(e) => tracing::warn!("Could not record the turn for /undo: {e}"),
            }
        }
        let usage = self.engine.last_turn.usage;
        let mut facts = Vec::new();
        if usage.input + usage.output > 0 {
            let cached = match usage.cached {
                0 => String::new(),
                n => format!(" ({n} cached)"),
            };
            let (input, output) = (usage.input, usage.output);
            facts.push(format!("{input} tokens in{cached}, {output} out"));
        }
        facts.push(format!("{seconds}s"));
        note(&facts.join(" · "));
        self.save_metrics();
    }

    fn save_metrics(&self) {
        if let Some(metrics) = &self.engine.metrics
            && let Ok(dir) = config::get_state_dir()
            && let Err(e) = metrics.flush_to_disk(&dir.join("sessions"))
        {
            tracing::warn!("Could not save the metrics of this session: {e:#}");
        }
    }

    /// Continue an earlier session. Says what went wrong if that is not possible.
    fn resume(&mut self, id: &str) {
        let load = || -> Result<Option<(SessionMeta, Vec<serde_json::Value>)>> {
            let Some(meta) = persistence::list_sessions()?
                .into_iter()
                .find(|s| s.id == id)
            else {
                return Ok(None);
            };
            let messages = Session::load_messages(&meta.path)?;
            Ok(Some((meta, messages)))
        };
        match load() {
            Ok(Some((meta, messages))) => {
                ok(&format!("Resumed '{id}' ({} messages).", messages.len()));
                display::history(&messages);
                self.engine.global_messages = messages;
                self.engine.session.id = meta.id;
                self.engine.session.path = meta.path;
                if let Some(metrics) = self.engine.metrics.as_mut() {
                    metrics.session_id = id.to_string();
                }
            }
            Ok(None) => fail(&format!("Session '{id}' not found. Run /sessions to list.")),
            Err(e) => fail(&format!("Could not load session '{id}': {e:#}")),
        }
    }

    /// Save what is worth keeping, say how to continue, and end the program.
    async fn quit(&mut self) -> ! {
        if !self.engine.global_messages.is_empty() {
            println!("\n🧠 [Memory] Generating session reflection summary...");
            let saved = save_session_summary(
                self.engine.model.as_ref(),
                self.engine.memory.as_mut(),
                &self.engine.global_messages,
                &self.engine.session.id,
            )
            .await;
            match saved {
                Ok(Some(path)) => {
                    println!("✔ [Memory] Session summary saved to {}", path.display());
                }
                Ok(None) => {}
                Err(e) => eprintln!("⚠️  [Memory] Could not save a session summary: {e:#}"),
            }
        }
        self.save_metrics();

        // In raw mode a new line would not start at the left edge.
        let _ = crossterm::terminal::disable_raw_mode();
        print!("\x1b[?2004l");
        self.print_farewell();
        let _ = std::io::stdout().flush();
        if let Some(telemetry) = crate::core::TelemetryManager::global() {
            telemetry.shutdown_sync();
        }
        crate::tools::process::kill_all();
        std::process::exit(0)
    }

    fn print_farewell(&self) {
        let summary = self.engine.metrics.as_ref().map(MetricsCollector::summary);
        let (turns, calls) = summary.map_or((0, 0), |s| (s.turn_count, s.total_tool_calls));
        let turns = match turns {
            0 => self.earlier_requests().len(),
            n => n,
        };
        let seconds = (Local::now() - self.started).num_seconds();
        let duration = match seconds / 60 {
            0 => format!("{seconds}s"),
            minutes => format!("{minutes}m {}s", seconds % 60),
        };
        let id = &self.engine.session.id;
        println!("\n{}", style("Resume this session with:").bold().cyan());
        println!("  helix --resume {id}\n");
        println!("Session:        {id}");
        println!("Duration:       {duration}");
        println!(
            "Messages:       {} ({turns} user, {calls} tool calls)\n",
            self.engine.global_messages.len()
        );
    }
}

struct ContextUse {
    messages: usize,
    /// System prompt and tool descriptions.
    fixed: usize,
    window: usize,
}

impl ContextUse {
    fn total(&self) -> usize {
        self.messages + self.fixed
    }

    fn percent(&self) -> f64 {
        self.total() as f64 / self.window as f64 * 100.0
    }
}

/// Hands messages typed during the turn to the engine.
fn inbox(steering: Arc<Steering>) -> Box<dyn FnMut() -> Option<String> + Send> {
    Box::new(move || {
        let messages = steering.take_queued();
        (!messages.is_empty()).then(|| {
            format!(
                "The user sent this while you were working. Take it into account and continue:\n{}",
                messages.join("\n\n")
            )
        })
    })
}

const SESSION_SUMMARY_PROMPT: &str = "Summarize a coding session for someone who continues the work later. \
    Report only what the transcript shows, in under 300 words of Markdown, without an introduction \
    or closing remarks. Use this format:\n\
    # Session Summary: [Brief title]\n\
    - **Core Goal**: [One sentence]\n\
    - **Successful Implementations**: [Changes, tools or commands that were shown to work]\n\
    - **Errors & Blockers Resolved**: [Problems and how they were solved]\n\
    - **Key Context Patterns**: [Conventions of the project that were discovered]";

/// Summarize a session, save the summary and index it for the current workspace. Returns where
/// it was saved, or `None` if there was nothing to summarize.
async fn save_session_summary(
    model: &dyn ModelAdapter,
    memory: Option<&mut HelixMemoryEngine>,
    messages: &[serde_json::Value],
    session_id: &str,
) -> Result<Option<PathBuf>> {
    if !messages.iter().any(|m| context::user_input(m).is_some()) {
        return Ok(None);
    }
    let request = serde_json::json!({
        "role": "user",
        "content": format!(
            "Summarize this session.\n\n<transcript>\n{}\n</transcript>",
            context::transcript(messages, 1_500, 30_000)
        ),
    });
    let response = model
        .call(SESSION_SUMMARY_PROMPT, &[request], vec![], None)
        .await?;
    let crate::model::ModelResponse::EndTurn(summary) = response else {
        return Ok(None);
    };
    if summary.trim().is_empty() {
        return Ok(None);
    }
    let summary = persistence::redact_secrets(&summary);

    let dir = config::get_state_dir()?.join("memory").join("sessions");
    config::create_private_dir(&dir)?;
    let path = dir.join(format!("{session_id}.md"));
    config::write_private(&path, summary.as_bytes())?;
    if let Some(memory) = memory {
        // Scoped to this workspace: details of one project must not surface in another.
        let workspace = std::env::current_dir()?;
        memory.insert(&summary, None, &workspace.to_string_lossy())?;
    }
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_not_commands() {
        assert!(is_command("/help"));
        assert!(is_command("/use openai gpt"));
        assert!(is_command("/use a/b"));
        assert!(!is_command("/home/me/x is broken"));
        assert!(!is_command("what is /help"));
        assert!(!is_command(""));
    }
}
