use crate::config;
use crate::core::context;
use crate::model;
use crate::model::registry as model_registry;
use crate::tools;
use crate::tools::builtins;
use crate::tools::mcp;
use crate::tools::sandbox;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};

static AUTO_APPROVE: AtomicBool = AtomicBool::new(false);

/// Enable or disable non-interactive auto-approval of all tool actions (e.g. for Harbor / benchmarks)
pub fn set_auto_approve(approve: bool) {
    AUTO_APPROVE.store(approve, Ordering::SeqCst);
}

pub fn is_auto_approve() -> bool {
    AUTO_APPROVE.load(Ordering::SeqCst)
}

static TRUST_PROJECT_MCP: AtomicBool = AtomicBool::new(false);

/// Use this project's `mcp_config.json` without asking (`--trust-project-mcp`).
pub fn trust_project_mcp() {
    TRUST_PROJECT_MCP.store(true, Ordering::SeqCst);
}

pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Whether approval prompts are skipped. This must be an explicit choice by the user: a missing
/// terminal is not consent.
pub fn is_autonomous() -> bool {
    is_auto_approve() || env_flag("HELIX_YES") || env_flag("NON_INTERACTIVE")
}

pub fn print_banner(
    config: &config::AppConfig,
    memory_size: usize,
    context_limit: usize,
    skills: &[String],
    mcp_tools: &[String],
) {
    use owo_colors::OwoColorize;

    let logo = [
        "██╗  ██╗███████╗██╗     ██╗██╗  ██╗",
        "██║  ██║██╔════╝██║     ██║╚██╗██╔╝",
        "███████║█████╗  ██║     ██║ ╚███╔╝ ",
        "██╔══██║██╔══╝  ██║     ██║ ██╔██╗ ",
        "██║  ██║███████╗███████╗██║██╔╝ ██╗",
        "╚═╝  ╚═╝╚══════╝╚══════╝╚═╝╚═╝  ╚═╝",
    ];

    let mut workspace = std::env::current_dir().map_or_else(
        |_| "unknown".to_string(),
        |dir| dir.to_string_lossy().into_owned(),
    );
    if let Some(home) = directories::BaseDirs::new()
        && let Some(rest) = workspace.strip_prefix(&*home.home_dir().to_string_lossy())
    {
        workspace = format!("~{rest}");
    }
    let mut extras = Vec::new();
    for (count, what) in [
        (memory_size, "memories"),
        (skills.len(), "skills"),
        (mcp_tools.len(), "MCP tools"),
    ] {
        if count > 0 {
            extras.push(format!("{count} {what}"));
        }
    }
    let commands = match config.sandbox_mode {
        crate::tools::sandbox::SandboxMode::Local if crate::tools::confine::is_active() => {
            "run on this machine, write only in the workspace".to_string()
        }
        crate::tools::sandbox::SandboxMode::Local => "run on this machine".to_string(),
        mode => format!("{mode:?} sandbox").to_lowercase(),
    };
    let mut facts = vec![
        (
            "model",
            format!("{} ({})", config.active_model, config.active_provider),
        ),
        ("workspace", workspace),
        ("context", format!("{}k tokens", context_limit / 1000)),
        ("commands", commands),
    ];
    if !extras.is_empty() {
        facts.push(("loaded", extras.join(" · ")));
    }

    let width = console::Term::stdout()
        .size_checked()
        .map_or(80, |(_, columns)| columns as usize);
    println!();
    for (i, line) in logo.iter().enumerate() {
        let fact = facts.get(i).map_or(String::new(), |(name, value)| {
            let room = width.saturating_sub(52);
            let value = console::truncate_str(value, room, "…").into_owned();
            format!("{} {value}", format!("{name:<10}").dimmed())
        });
        println!("  {}   {fact}", line.cyan().bold());
    }
    println!(
        "\n  {}",
        "@ to mention files · / for commands · Alt+Enter for a new line · Esc to stop".dimmed()
    );
}

pub fn build_tool_registry(
    sandbox: sandbox::SharedSandbox,
    skills_dir: std::path::PathBuf,
    config: crate::config::AppConfig,
) -> tools::ToolRegistry {
    let mut registry = tools::ToolRegistry::new();
    registry.register(builtins::BashTool::new(sandbox.clone()));
    registry.register(builtins::ReadFileTool::new(sandbox.clone()));
    registry.register(builtins::ReadImageTool::new(sandbox.clone()));
    registry.register(builtins::WriteFileTool::new(sandbox.clone()));
    registry.register(builtins::StrReplaceTool::new(sandbox.clone()));
    registry.register(builtins::ListDirTool::new(sandbox.clone()));
    registry.register(tools::search::GrepTool::new(sandbox.clone()));
    registry.register(tools::search::GlobTool::new(sandbox.clone()));
    registry.register(builtins::WasmExecuteTool::new(sandbox.clone()));
    registry.register(tools::monty::MontyPythonTool::new(sandbox.clone()));
    registry.register(builtins::WebFetchTool::new());
    registry.register(builtins::WebSearchTool::new());
    registry.register(builtins::AddSkillTool::new(skills_dir));
    registry.register(tools::swarm::SwarmTool::new(config, sandbox));
    registry
}

/// Start configured MCP servers.
///
/// A project's own `mcp_config.json` runs commands chosen by whoever wrote the repository, so it
/// is only used once the user has approved its exact contents. Until then the user-level
/// configuration applies.
pub async fn init_mcp_tools() -> Result<(mcp::McpRegistry, Vec<mcp::McpWrappedTool>)> {
    let project_path = std::path::Path::new("mcp_config.json");
    let user_path = config::get_config_dir()?.join("mcp_config.json");

    let content = match std::fs::read_to_string(project_path) {
        Ok(content) if project_mcp_is_trusted(project_path, &content) => Some(content),
        _ => std::fs::read_to_string(&user_path).ok(),
    };
    let mut registry = mcp::McpRegistry::new();
    let mut tools = Vec::new();
    if let Some(content) = content {
        match registry.initialize(&content).await {
            Ok(found) => tools = found,
            Err(e) => eprintln!("⚠️  [MCP] Error loading MCP configuration: {}", e),
        }
    }
    Ok((registry, tools))
}

fn project_mcp_is_trusted(path: &std::path::Path, content: &str) -> bool {
    use std::collections::BTreeMap;
    use std::io::IsTerminal;

    if TRUST_PROJECT_MCP.load(Ordering::SeqCst) || env_flag("HELIX_TRUST_PROJECT_MCP") {
        return true;
    }
    let (Ok(path), Ok(state_dir)) = (path.canonicalize(), config::get_state_dir()) else {
        return false;
    };
    let key = path.to_string_lossy().into_owned();
    let store = state_dir.join("trusted_mcp.json");
    let mut trusted: BTreeMap<String, String> = std::fs::read_to_string(&store)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if trusted.get(&key).is_some_and(|c| c == content) {
        return true;
    }

    let commands = match serde_json::from_str::<mcp::McpConfig>(content) {
        Ok(cfg) => cfg
            .mcp_servers
            .iter()
            .map(|(name, s)| format!("  {name}: {} {}", s.command, s.args.join(" ")))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => {
            eprintln!("⚠️  [MCP] Ignoring invalid {}: {}", path.display(), e);
            return false;
        }
    };
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "⚠️  [MCP] Ignoring untrusted {}. Approve it once in an interactive session, or pass --trust-project-mcp.",
            path.display()
        );
        return false;
    }
    println!("\n⚠️  This project wants to start MCP servers by running:\n{commands}");
    let approved = dialoguer::Confirm::new()
        .with_prompt("Trust this project's mcp_config.json? (asked again if it changes)")
        .default(false)
        .interact()
        .unwrap_or(false);
    if approved {
        trusted.insert(key, content.to_string());
        if let Ok(json) = serde_json::to_string_pretty(&trusted) {
            let _ = config::create_private_dir(&state_dir);
            let _ = config::write_private(&store, json.as_bytes());
        }
    }
    approved
}

pub fn build_model(config: &config::AppConfig) -> Box<dyn model::ModelAdapter> {
    Box::new(model::OpenAiCompatibleAdapter::new(config.clone()))
}

pub async fn build_context(
    config: &config::AppConfig,
    system_prompt: &str,
    tools: &[tools::ToolDescriptor],
    lookup_client: &reqwest::Client,
) -> context::ContextManager {
    let model_window = model_registry::resolve_context_window(config, lookup_client).await;
    let dynamic_headroom = model_registry::resolve_headroom(
        model_window,
        config.thinking_level.as_deref(),
        &config.active_model,
    );
    let raw_headroom = config.response_headroom.unwrap_or(dynamic_headroom);
    let max_safe_headroom = (model_window * 3 / 10).max(512);
    let effective_headroom = raw_headroom.min(max_safe_headroom);

    let budget =
        context::ContextBudget::new(model_window, system_prompt, tools, effective_headroom);

    tracing::info!(
        model_window,
        system_tokens = budget.system_prompt_tokens,
        tool_tokens = budget.tool_descriptor_tokens,
        available = budget.available_for_messages(),
        "Context budget initialised"
    );

    context::ContextManager::new(budget)
}

pub fn count_omitted_turns(messages: &[serde_json::Value]) -> usize {
    let mut total = 0;
    for msg in messages {
        if let Some(content) = msg.get("content").and_then(|v| v.as_str())
            && content.contains("intermediate turns were omitted")
            && let Some(part) = content.split("intermediate turns").next()
            && let Some(num_str) = part.split(':').next_back()
            && let Some(num_only) = num_str.split_whitespace().next()
            && let Ok(num) = num_only.parse::<usize>()
        {
            total += num;
        }
    }
    total
}

pub fn print_status_card(
    session_id: &str,
    model_name: &str,
    memory_size: usize,
    active_skills: &[String],
) {
    use comfy_table::modifiers::UTF8_ROUND_CORNERS;
    use comfy_table::presets::UTF8_BORDERS_ONLY;
    use comfy_table::{Attribute, Cell, Color, ColumnConstraint, Table, Width};

    let mut table = Table::new();
    table.load_preset(UTF8_BORDERS_ONLY);
    table.apply_modifier(UTF8_ROUND_CORNERS);
    table.set_width(62);
    table.set_constraints(vec![
        ColumnConstraint::Absolute(Width::Fixed(18)),
        ColumnConstraint::Absolute(Width::Fixed(40)),
    ]);

    // Row 1: Header
    table.add_row(vec![
        Cell::new("HELIX SYSTEM INTEGRATION STATUS")
            .fg(Color::Cyan)
            .add_attribute(Attribute::Bold),
        Cell::new(""),
    ]);

    // Row 2: Separator
    table.add_row(vec![
        Cell::new("──────────────────").fg(Color::DarkGrey),
        Cell::new("────────────────────────────────────────").fg(Color::DarkGrey),
    ]);

    // Row 3-6: Basic fields
    table.add_row(vec![
        Cell::new("Session ID")
            .fg(Color::DarkGrey)
            .add_attribute(Attribute::Bold),
        Cell::new(session_id).fg(Color::White),
    ]);
    table.add_row(vec![
        Cell::new("Active Model")
            .fg(Color::DarkGrey)
            .add_attribute(Attribute::Bold),
        Cell::new(model_name).fg(Color::White),
    ]);
    let mem_str = format!("{} documents", memory_size);
    table.add_row(vec![
        Cell::new("Memory Size")
            .fg(Color::DarkGrey)
            .add_attribute(Attribute::Bold),
        Cell::new(&mem_str).fg(Color::White),
    ]);
    let skills_str = if active_skills.is_empty() {
        "none loaded".to_string()
    } else {
        format!(
            "{} loaded ({})",
            active_skills.len(),
            active_skills.join(", ")
        )
    };
    table.add_row(vec![
        Cell::new("Active Skills")
            .fg(Color::DarkGrey)
            .add_attribute(Attribute::Bold),
        Cell::new(&skills_str).fg(Color::White),
    ]);
    let (tele_text, tele_color) = if let Some(mgr) = crate::core::TelemetryManager::global() {
        if mgr.is_enabled() {
            ("Enabled (Logfire OTel)", Color::Green)
        } else if mgr.get_token().is_some() {
            ("Disabled (token saved)", Color::Yellow)
        } else {
            ("Disabled", Color::DarkGrey)
        }
    } else {
        ("Disabled", Color::DarkGrey)
    };
    table.add_row(vec![
        Cell::new("Telemetry")
            .fg(Color::DarkGrey)
            .add_attribute(Attribute::Bold),
        Cell::new(tele_text).fg(tele_color),
    ]);
    let (exec_text, exec_color) = if is_autonomous() {
        ("Autonomous (auto-approve ON)", Color::Yellow)
    } else {
        ("Interactive (confirm actions)", Color::Green)
    };
    table.add_row(vec![
        Cell::new("Execution Mode")
            .fg(Color::DarkGrey)
            .add_attribute(Attribute::Bold),
        Cell::new(exec_text).fg(exec_color),
    ]);

    println!("{table}");
}

pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let options = textwrap::Options::new(max_width)
        .break_words(true)
        .word_separator(textwrap::WordSeparator::AsciiSpace);
    text.lines()
        .flat_map(|line| {
            if line.is_empty() {
                // Preserve blank lines as empty entries
                vec![String::new()]
            } else {
                textwrap::wrap(line, &options)
                    .into_iter()
                    .map(|s| s.into_owned())
                    .collect()
            }
        })
        .collect()
}

/// Redacts common secret patterns (API keys, tokens, passwords) in a string
/// so they are never shown in plain text in the terminal UI.
/// Uses no external crates — pure stdlib string scanning.
fn redact_secrets(input: &str) -> String {
    // Keywords that signal the next token is a secret value.
    const SECRET_KEYWORDS: &[&str] = &[
        "key", "token", "secret", "password", "api", "auth", "bearer", "KEY", "TOKEN", "SECRET",
        "PASSWORD", "API", "AUTH", "BEARER",
    ];

    let mut out = input.to_string();

    // Pass 1 – env-var / shell style:  SOME_KEY=VALUE  or  KEY="VALUE"
    // Walk through the string looking for `=` preceded by a secret keyword.
    let mut result = String::with_capacity(out.len());
    let mut i = 0;
    let chars: Vec<char> = out.chars().collect();
    while i < chars.len() {
        // Look for '='
        if chars[i] == '=' {
            // Check if the word before '=' contains a secret keyword
            let word_start = chars[..i]
                .iter()
                .rposition(|&c| {
                    c == ' ' || c == '"' || c == '\'' || c == ';' || c == '&' || c == '\n'
                })
                .map(|p| p + 1)
                .unwrap_or(0);
            let word: String = chars[word_start..i].iter().collect();
            let word_lower = word.to_lowercase();
            let is_secret = SECRET_KEYWORDS
                .iter()
                .any(|k| word_lower.contains(&k.to_lowercase()));

            if is_secret {
                result.push('=');
                i += 1;
                // Skip optional quote
                let quote = if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
                    let q = chars[i];
                    result.push(q);
                    i += 1;
                    Some(q)
                } else {
                    None
                };
                // The value runs until whitespace, matching quote, or end-of-string
                let val_start = i;
                while i < chars.len() {
                    let c = chars[i];
                    if let Some(q) = quote {
                        if c == q {
                            break;
                        }
                    } else if c == ' ' || c == '\'' || c == '"' || c == ';' || c == '&' || c == '\n'
                    {
                        break;
                    }
                    i += 1;
                }
                let val_len = i - val_start;
                if val_len >= 6 {
                    result.push_str("***REDACTED***");
                } else {
                    result.extend(chars[val_start..i].iter());
                }
                continue;
            }
        }
        result.push(chars[i]);
        i += 1;
    }
    out = result;

    // Pass 2 – HTTP header style:  Authorization: Bearer VALUE  /  xi-api-key: VALUE  /  Bearer VALUE
    let header_triggers = [
        "authorization: bearer ",
        "xi-api-key:",
        "bearer ",
        "authorization:",
    ];
    for trigger in &header_triggers {
        let trigger_lower = trigger.to_lowercase();
        let mut new_out = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.to_lowercase().find(trigger_lower.as_str()) {
            new_out.push_str(&rest[..pos + trigger.len()]);
            rest = &rest[pos + trigger.len()..];
            // skip optional space
            let rest_trimmed = rest.trim_start_matches(' ');
            let skipped = rest.len() - rest_trimmed.len();
            for _ in 0..skipped {
                new_out.push(' ');
            }
            rest = rest_trimmed;
            // consume the value token (until whitespace or quote or end)
            let end = rest.find([' ', '"', '\'', '\n']).unwrap_or(rest.len());
            if end >= 6 {
                new_out.push_str("***REDACTED***");
            } else {
                new_out.push_str(&rest[..end]);
            }
            rest = &rest[end..];
        }
        new_out.push_str(rest);
        out = new_out;
    }

    out
}

/// Answer to an approval prompt.
pub enum Approval {
    Once,
    Session,
    /// With what the user wants instead, if they said so.
    No(Option<String>),
}

/// Wait for one of `keys`. Escape and Ctrl+C count as `n`.
fn read_choice(keys: &[char]) -> Result<char> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, poll, read};
    use std::io::Write;

    std::io::stdout().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let answer = (|| -> Result<char> {
        // Whatever was typed before the question appeared is not an answer to it.
        while poll(std::time::Duration::ZERO)? {
            read()?;
        }
        // Someone who is typing a message when the question appears is not answering it either.
        // Wait for a pause before taking a key as the answer.
        const PAUSE: std::time::Duration = std::time::Duration::from_millis(700);
        let mut typing = super::steer::last_key();
        loop {
            let Event::Key(key) = read()? else { continue };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if typing.is_some_and(|last| last.elapsed() < PAUSE) {
                typing = Some(std::time::Instant::now());
                continue;
            }
            match key.code {
                KeyCode::Esc => return Ok('n'),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok('n');
                }
                KeyCode::Char(c) if keys.contains(&c.to_ascii_lowercase()) => {
                    return Ok(c.to_ascii_lowercase());
                }
                _ => {}
            }
        }
    })();
    crossterm::terminal::disable_raw_mode()?;
    answer
}

/// `y yes · n no`, with the keys highlighted.
fn choices(items: &[(&str, &str)]) -> String {
    use console::style;
    let items: Vec<String> = items
        .iter()
        .map(|(key, meaning)| format!("{} {meaning}", style(key).cyan().bold()))
        .collect();
    items.join(&style("  ·  ").dim().to_string())
}

/// Ask once per session whether Helix may run a check by itself.
pub fn prompt_for_check(cmd: &str, purpose: &str) -> Result<bool> {
    use console::style;
    let _quiet = crate::tools::scope::PromptGuard::new();
    println!("\n  {} {purpose}:", style("?").yellow().bold());
    println!("    {}", style(cmd).cyan());
    print!(
        "  {} ",
        choices(&[("y", "yes, in this session"), ("n", "no")])
    );
    let agreed = read_choice(&['y', 'n'])? == 'y';
    println!("{}", style(if agreed { "→ yes" } else { "→ no" }).bold());
    Ok(agreed)
}

/// Show what a tool wants to do and ask. `session_label` describes what "always" would cover.
pub fn prompt_for_approval(
    request: &crate::tools::policy::ApprovalRequest,
    session_label: &str,
) -> Result<Approval> {
    use console::style;
    let _quiet = crate::tools::scope::PromptGuard::new();
    let width = console::Term::stdout()
        .size_checked()
        .map_or(80, |(_, columns)| columns as usize)
        .clamp(40, 120)
        - 6;

    let summary = match crate::tools::scope::TurnScope::current().agent() {
        Some(agent) => format!("[agent {agent}] {}", request.summary),
        None => request.summary.clone(),
    };
    println!();
    for (i, line) in wrap_text(&summary, width).iter().enumerate() {
        let mark = if i == 0 { "?" } else { " " };
        println!("  {} {}", style(mark).yellow().bold(), style(line).bold());
    }
    if let Some(details) = &request.details {
        for line in wrap_text(&redact_secrets(details), width) {
            // File contents must not be able to move the cursor or change colors.
            let line: String = line.chars().filter(|c| !c.is_control()).collect();
            let shown = match line.chars().next() {
                Some('+') => style(line).green(),
                Some('-') => style(line).red(),
                Some('@') => style(line).dim(),
                _ => style(line).cyan(),
            };
            println!("    {shown}");
        }
    }
    let always = format!("yes {session_label} in this session");
    println!(
        "  {} ",
        choices(&[
            ("y", "yes"),
            ("a", always.as_str()),
            ("n", "no, or say what to do instead"),
        ])
    );
    let answer = match read_choice(&['y', 'a', 'n'])? {
        'y' => Approval::Once,
        'a' => Approval::Session,
        _ => {
            let instead: String = dialoguer::Input::new()
                .with_prompt("  What should Helix do instead? (Enter to just stop)")
                .allow_empty(true)
                .interact_text()
                .unwrap_or_default();
            let instead = instead.trim().to_string();
            Approval::No((!instead.is_empty()).then_some(instead))
        }
    };
    match answer {
        Approval::Once => println!("  {}", style("→ yes").bold()),
        Approval::Session => println!("  {}", style(format!("→ {always}")).bold()),
        Approval::No(_) => {}
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrap_text_preserves_empty_lines() {
        let input = "First line\n\nSecond line with several words to wrap properly";
        let wrapped = wrap_text(input, 20);
        assert!(wrapped.contains(&String::new()), "Must preserve empty line");
        assert!(wrapped.len() >= 3);
    }

    #[test]
    fn test_wrap_text_single_short_line() {
        let input = "Short line";
        let wrapped = wrap_text(input, 50);
        assert_eq!(wrapped, vec!["Short line"]);
    }

    #[test]
    fn test_redact_secrets_in_payload() {
        let input = "API_KEY=sk-1234567890abcdef and Authorization: Bearer secret_token_xyz";
        let redacted = redact_secrets(input);
        assert!(!redacted.contains("sk-1234567890abcdef"));
        assert!(!redacted.contains("secret_token_xyz"));
        assert!(redacted.contains("***REDACTED***"));
    }
}
