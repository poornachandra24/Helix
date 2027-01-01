#![allow(clippy::needless_borrow, clippy::collapsible_if, clippy::print_literal)]

use anyhow::Result;
use console::style;
use owo_colors::OwoColorize;
use std::io::{self, Write};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use crate::config;
use crate::core::checkpoint;
use crate::core::context;
use crate::core::engine;
use crate::core::metrics;
use crate::core::persistence;
use crate::core::prompt;
use crate::memory;
use crate::memory::skills;
use crate::tools::policy;
use crate::tools::sandbox;
use chrono::Local;

use super::editor::{Editor, Input};
use super::helpers::{
    build_context, build_model, build_tool_registry, count_omitted_turns, init_mcp_tools,
    print_banner, print_status_card, wrap_text,
};
use super::steer::Steering;

static PROVIDER_MODELS: std::sync::OnceLock<
    std::sync::RwLock<std::collections::HashMap<String, Vec<String>>>,
> = std::sync::OnceLock::new();

fn get_cached_models(provider_name: &str) -> Vec<String> {
    if let Some(lock) = PROVIDER_MODELS.get() {
        if let Ok(map) = lock.read() {
            for (p_name, models) in map.iter() {
                if p_name.eq_ignore_ascii_case(provider_name) {
                    return models.clone();
                }
            }
        }
    }
    Vec::new()
}

fn populate_model_cache(config: &config::AppConfig) {
    let _lock =
        PROVIDER_MODELS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()));
    let client = reqwest::Client::new();

    for provider in &config.providers {
        let provider = provider.clone();
        let client = client.clone();
        tokio::spawn(async move {
            let mut models = Vec::new();
            let base = provider.base_url.trim_end_matches('/');
            match provider.api_format {
                config::ApiFormat::OllamaNative => {
                    let url = if base.ends_with("/api/tags") {
                        base.to_string()
                    } else if base.ends_with("/api") {
                        format!("{}/tags", base)
                    } else {
                        format!("{}/api/tags", base)
                    };
                    let mut req = client
                        .get(&url)
                        .timeout(std::time::Duration::from_millis(3000));
                    if let Some(key) = &provider.api_key {
                        req = req.bearer_auth(key);
                    }
                    if let Ok(resp) = req.send().await {
                        if resp.status().is_success() {
                            if let Ok(val) = resp.json::<serde_json::Value>().await {
                                if let Some(arr) = val["models"].as_array() {
                                    for m in arr {
                                        if let Some(name) = m["name"].as_str() {
                                            models.push(name.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                config::ApiFormat::OpenAiCompatible => {
                    let url = if base.ends_with("/models") {
                        base.to_string()
                    } else {
                        format!("{}/models", base)
                    };
                    let mut req = client
                        .get(&url)
                        .timeout(std::time::Duration::from_millis(3000));
                    if let Some(key) = &provider.api_key {
                        req = req.bearer_auth(key);
                    }
                    if let Ok(resp) = req.send().await {
                        if resp.status().is_success() {
                            if let Ok(val) = resp.json::<serde_json::Value>().await {
                                if let Some(arr) = val["data"].as_array() {
                                    for m in arr {
                                        if let Some(id) = m["id"].as_str() {
                                            models.push(id.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !models.is_empty() {
                models.sort();
                if let Some(lock) = PROVIDER_MODELS.get() {
                    if let Ok(mut map) = lock.write() {
                        map.insert(provider.name.clone(), models);
                    }
                }
            }
        });
    }
}

/// Returns the usable content width for boxed output, re-queried live so
/// resizing the terminal mid-session is automatically reflected next turn.
#[inline]
fn get_content_width() -> usize {
    let cols = console::Term::stdout()
        .size_checked()
        .map(|(_, c)| c as usize)
        .unwrap_or(80);
    // Leave 8 columns for the box borders + padding, floor at 40.
    cols.saturating_sub(8).max(40)
}

fn print_message(role: &str, content: &str) {
    let content_width = get_content_width();
    let trimmed = content.trim();
    if role == "user" {
        let user_border = |s: &str| s.blue().to_string();
        let user_header = |s: &str| s.blue().bold().to_string();
        let user_pipe = "│".blue().to_string();

        let title = "You";
        let dashes_count = content_width.saturating_sub(title.len());
        print!("  ");
        print!("{}", user_border("╭── "));
        print!("{}", user_header(title));
        println!(
            "{}",
            user_border(&format!(" {}╮", "─".repeat(dashes_count)))
        );
        let wrapped_user = wrap_text(trimmed, content_width);
        for line in wrapped_user {
            let expanded_line = line.replace('\t', "    ");
            let padded = format!("  {:width$}  ", expanded_line, width = content_width);
            println!("  {}{}{}", user_pipe, padded, user_pipe);
        }
        println!(
            "  {}",
            user_border(&format!("╰{}╯", "─".repeat(content_width + 4)))
        );
    } else {
        let border_color_fn = |s: &str| s.yellow().to_string();
        let header_color_fn = |s: &str| s.yellow().bold().to_string();
        let assistant_pipe = "│".yellow().to_string();

        let title = "Helix";
        let dashes_count = content_width.saturating_sub(title.len());
        print!("  ");
        print!("{}", border_color_fn("╭── "));
        print!("{}", header_color_fn(title));
        println!(
            "{}",
            border_color_fn(&format!(" {}╮", "─".repeat(dashes_count)))
        );
        let wrapped_assistant = wrap_text(trimmed, content_width);
        for line in wrapped_assistant {
            let expanded_line = line.replace('\t', "    ");
            let padded = format!("  {:width$}  ", expanded_line, width = content_width);
            println!("  {}{}{}", assistant_pipe, padded, assistant_pipe);
        }
        println!(
            "  {}",
            border_color_fn(&format!("╰{}╯", "─".repeat(content_width + 4)))
        );
    }
}

fn print_help() {
    use comfy_table::presets::NOTHING;
    use comfy_table::{Cell, ColumnConstraint, Table, Width};
    use owo_colors::OwoColorize;

    println!("\n  {}", "HELIX CLI SYSTEM COMMANDS".cyan().bold());
    println!("  {}", "─".repeat(50).dimmed());

    let mut table = Table::new();
    table.load_preset(NOTHING);
    table.set_width(80);
    table.set_constraints(vec![
        ColumnConstraint::Absolute(Width::Fixed(26)),
        ColumnConstraint::Absolute(Width::Fixed(50)),
    ]);

    // Section 1
    table.add_row(vec![
        Cell::new("Core Commands & Session Control:")
            .fg(comfy_table::Color::DarkGrey)
            .add_attribute(comfy_table::Attribute::Bold),
        Cell::new(""),
    ]);

    let general = vec![
        ("/help", "show this command guide"),
        (
            "/status",
            "show active model, context budget, memory & execution mode",
        ),
        ("/clear", "reset current chat history context"),
        (
            "/forget | /purge",
            "delete the last user/assistant turn from active history, session file, and memory",
        ),
        ("/swarm <goal>", "split a large task among parallel agents"),
        ("/verify", "run the project's tests now"),
        (
            "/undo",
            "restore the files changed by the last turn (git repositories only)",
        ),
        (
            "/permissions [clear]",
            "show allow/deny rules, or drop approvals given this session",
        ),
        ("/config", "reconfigure active provider / model"),
        ("/providers", "list configured API providers"),
        (
            "/use <name> [model]",
            "hot-switch provider/model in the current session",
        ),
        ("/sessions", "list previous chat sessions"),
        (
            "/resume <id>",
            "load a past session into the active context",
        ),
        (
            "/memory [query]",
            "search/manage semantic memory (use --clear to wipe)",
        ),
        (
            "/ontology [cmd]",
            "inspect/edit local user & workspace ontology (add, link, pin, forget)",
        ),
        (
            "/thinking [level]",
            "set or show reasoning effort/budget (low, medium, high, off, or tokens)",
        ),
        (
            "/auto [on|off|toggle]",
            "toggle autonomous execution mode (auto-approve tool calls)",
        ),
        (
            "/mcp",
            "show connected MCP servers, tools, and initialization status",
        ),
        (
            "/telemetry | /trace [on|off]",
            "toggle Logfire OpenTelemetry tracing and token management",
        ),
        ("/exit | /quit", "exit the REPL session"),
    ];
    for (cmd, desc) in general {
        table.add_row(vec![
            Cell::new(format!("  {}", cmd)).fg(comfy_table::Color::Cyan),
            Cell::new(format!("—  {}", desc)).fg(comfy_table::Color::White),
        ]);
    }

    println!("{table}");
}

fn get_matching_commands_inline(input: &str, config: &config::AppConfig) -> Vec<(String, String)> {
    let mut commands = vec![
        ("/help".to_string(), "show this command guide".to_string()),
        (
            "/status".to_string(),
            "show active model, context budget, memory & execution mode".to_string(),
        ),
        (
            "/clear".to_string(),
            "reset current chat history context".to_string(),
        ),
        (
            "/forget".to_string(),
            "delete the last user/assistant turn from active history, session file, and memory"
                .to_string(),
        ),
        (
            "/swarm ".to_string(),
            "split a large task among parallel agents".to_string(),
        ),
        (
            "/verify".to_string(),
            "run the project's tests now".to_string(),
        ),
        (
            "/undo".to_string(),
            "restore the files changed by the last turn (git repositories only)".to_string(),
        ),
        (
            "/permissions".to_string(),
            "show allow/deny rules, or drop approvals given this session".to_string(),
        ),
        (
            "/config".to_string(),
            "reconfigure active provider / model".to_string(),
        ),
        (
            "/providers".to_string(),
            "list configured API providers".to_string(),
        ),
        (
            "/use".to_string(),
            "hot-switch provider/model in the current session".to_string(),
        ),
        (
            "/sessions".to_string(),
            "list previous chat sessions".to_string(),
        ),
        (
            "/resume".to_string(),
            "load a past session into the active context".to_string(),
        ),
        (
            "/memory".to_string(),
            "search/manage semantic memory (use --clear to wipe)".to_string(),
        ),
        (
            "/ontology".to_string(),
            "inspect/edit local user & workspace ontology (add, link, pin, forget)".to_string(),
        ),
        (
            "/thinking".to_string(),
            "set or show reasoning level (low, medium, high, off, or integer budget)".to_string(),
        ),
        (
            "/auto".to_string(),
            "toggle autonomous execution mode (on, off, toggle, status)".to_string(),
        ),
        (
            "/mcp".to_string(),
            "show connected MCP servers, tools, and initialization status".to_string(),
        ),
        (
            "/telemetry".to_string(),
            "toggle Logfire OpenTelemetry tracing and token management".to_string(),
        ),
        (
            "/trace".to_string(),
            "toggle Logfire OpenTelemetry tracing (alias for /telemetry)".to_string(),
        ),
        ("/exit".to_string(), "exit the REPL session".to_string()),
    ];

    let query = input.to_lowercase();
    let query_word = query.split_whitespace().next().unwrap_or("");
    if query_word.is_empty() || !query_word.starts_with('/') {
        return Vec::new();
    }

    if query_word.starts_with("/p") {
        commands.push((
            "/purge".to_string(),
            "delete the last user/assistant turn from active history, session file, and memory"
                .to_string(),
        ));
    }
    if query_word.starts_with("/q") {
        commands.push(("/quit".to_string(), "exit the REPL session".to_string()));
    }

    // Dynamic completions for /use
    if query_word == "/use" {
        let rest = if input.len() > 4 {
            &input[4..].trim_start()
        } else {
            ""
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.is_empty() || (parts.len() == 1 && !rest.ends_with(' ')) {
            let prefix = parts.first().unwrap_or(&"").to_lowercase();
            let mut matches = Vec::new();
            for p in &config.providers {
                if p.name.to_lowercase().starts_with(&prefix) {
                    matches.push((
                        format!("/use {}", p.name),
                        format!("switch active provider to '{}'", p.name),
                    ));
                }
            }
            if "auto".starts_with(&prefix) {
                matches.push((
                    "/use auto".to_string(),
                    "switch active provider to auto".to_string(),
                ));
            }
            return matches;
        } else {
            let provider_name = parts[0];
            let model_prefix = if parts.len() > 1 {
                parts[1].to_lowercase()
            } else {
                "".to_string()
            };
            let mut models = get_cached_models(provider_name);
            if models.is_empty() {
                models = vec![
                    "gemini-3.5-flash".to_string(),
                    "gemini-3.1-flash-lite".to_string(),
                    "gemini-3.5-pro".to_string(),
                    "gpt-4o".to_string(),
                    "gpt-4o-mini".to_string(),
                    "o3-mini".to_string(),
                    "claude-3-5-sonnet-latest".to_string(),
                    "claude-3-5-haiku-latest".to_string(),
                    "deepseek-chat".to_string(),
                    "deepseek-reasoner".to_string(),
                ];
            }
            if config
                .providers
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(provider_name))
            {
                models.insert(0, config.active_model.clone());
            }
            models.dedup();
            let mut matches = Vec::new();
            for m in models {
                if m.to_lowercase().starts_with(&model_prefix) {
                    matches.push((
                        format!("/use {} {}", provider_name, m),
                        format!("select model '{}' on provider '{}'", m, provider_name),
                    ));
                }
            }
            return matches;
        }
    }

    if query_word.starts_with("/re") {
        let sessions = crate::core::persistence::list_sessions().unwrap_or_default();
        let mut matches = Vec::new();
        let rest = if input.len() > 7 {
            &input[7..].trim_start()
        } else {
            ""
        };
        let mut count = 0;
        for s in sessions.iter() {
            if s.id.starts_with(rest) {
                matches.push((
                    format!("/resume {}", s.id),
                    format!(
                        "resume session from {}",
                        s.modified_at.format("%Y-%m-%d %H:%M")
                    ),
                ));
                count += 1;
                if count >= 5 {
                    break;
                }
            }
        }
        if !matches.is_empty() {
            return matches;
        }
    }

    commands
        .into_iter()
        .filter(|(cmd, _)| {
            let cmd_clean = cmd.split_whitespace().next().unwrap_or("");
            query_word == "/"
                || cmd_clean.starts_with(query_word)
                || query_word.starts_with(cmd_clean)
        })
        .collect()
}

pub async fn run_repl(mut app_config: config::AppConfig, resume_id: Option<String>) -> Result<()> {
    populate_model_cache(&app_config);
    // Banner is printed after engine is built so we can pass session/memory info
    let start_time = chrono::Local::now();

    let data_dir = config::get_data_dir()?;
    let skill_reg = skills::SkillRegistry::new(data_dir.join("skills"))?;
    let registered_skills = skill_reg.list_skills();
    let session = persistence::Session::new(resume_id.as_deref())?;
    let sandbox = sandbox::SharedSandbox::new(app_config.sandbox_mode);
    let mut tools =
        build_tool_registry(sandbox.clone(), data_dir.join("skills"), app_config.clone());

    // Initialize MCP tools without automatically registering them into the active tool registry
    let (mut _mcp_registry, mcp_tools) = init_mcp_tools().await?;

    let mcp_config_path = std::path::Path::new("mcp_config.json");
    let user_mcp_config_path = config::get_config_dir()?.join("mcp_config.json");
    let mut active_mcp_path = if mcp_config_path.exists() {
        mcp_config_path.to_path_buf()
    } else {
        user_mcp_config_path
    };
    let mut last_mcp_modified = active_mcp_path
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok());

    // Load available skills
    let mut all_skills = std::collections::HashMap::new();
    if let Ok(entries) = std::fs::read_dir(data_dir.join("skills")) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("");
            if path.is_file() && matches!(ext, "txt" | "md") {
                if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        all_skills.insert(name.to_string(), content);
                    }
                }
            }
        }
    }

    let mut all_mcp_map = std::collections::HashMap::new();
    let mut registered_mcps = Vec::new();
    for t in mcp_tools {
        let name = t.name.clone();
        registered_mcps.push(name.clone());
        all_mcp_map.insert(
            name,
            std::sync::Arc::new(t) as std::sync::Arc<dyn crate::tools::Tool>,
        );
    }
    registered_mcps.sort();

    let dynamic_state =
        std::sync::Arc::new(std::sync::Mutex::new(crate::tools::DynamicRegistryState {
            all_mcp_tools: all_mcp_map,
            all_skills,
            active_tools: std::collections::HashSet::new(),
            active_skills: std::collections::HashSet::new(),
            changed: false,
        }));

    // Register dynamic loader tools into tools
    tools.register(
        crate::tools::builtins::ListAvailableToolsAndSkillsTool::new(dynamic_state.clone()),
    );
    tools.register(crate::tools::builtins::LoadToolOrSkillTool::new(
        dynamic_state.clone(),
    ));
    tools.register(crate::tools::builtins::UnloadToolOrSkillTool::new(
        dynamic_state.clone(),
    ));

    // Store core tools copy for Engine
    let mut core_tools = std::collections::HashMap::new();
    for (name, tool) in &tools.tools {
        core_tools.insert(name.clone(), tool.clone());
    }

    let memory_dir = data_dir.join("memory");
    // Memory is optional: without its embedding model (e.g. offline first start) chat still works.
    let memory_engine = if crate::cli::helpers::env_flag("HELIX_NO_MEMORY") {
        None
    } else {
        memory::HelixMemoryEngine::new(&memory_dir)
            .inspect_err(|e| eprintln!("⚠️  Semantic memory is off for this session: {e:#}"))
            .ok()
    };

    let workspace = std::env::current_dir()?;
    let mut system_prompt = prompt::build(
        prompt::Surface::Terminal,
        app_config.sandbox_mode,
        &workspace,
    );

    // Shared HTTP client for model info lookups (separate from the inference client)
    let lookup_client = model_registry_build_lookup_client();

    // Dynamically resolve context window from provider APIs / OpenRouter catalogue
    let context = build_context(
        &app_config,
        &system_prompt,
        &tools.descriptors(),
        &lookup_client,
    )
    .await;
    let model = build_model(&app_config);

    let mut engine = engine::Engine::new(model, context, tools, session, core_tools, dynamic_state);
    if let Some(memory) = &memory_engine {
        memory.prepare(&workspace.to_string_lossy());
    }
    engine.memory = memory_engine;
    engine.checkpoints = checkpoint::Checkpoints::new(&workspace);
    engine.verifier = Some(crate::core::verify::Verifier::new(
        sandbox.clone(),
        app_config.verify.clone(),
    ));

    if let Some(r_id) = &resume_id {
        match persistence::list_sessions() {
            Ok(sessions) => {
                if let Some(meta) = sessions.into_iter().find(|s| &s.id == r_id) {
                    match persistence::Session::load_messages(&meta.path) {
                        Ok(msgs) => {
                            engine.global_messages = msgs;
                            println!(
                                "{}",
                                style(format!(
                                    "✔ Resumed session '{}' ({} messages loaded).",
                                    r_id,
                                    engine.global_messages.len()
                                ))
                                .green()
                            );
                            if !engine.global_messages.is_empty() {
                                println!();
                                print_history(&engine.global_messages);
                            }
                        }
                        Err(e) => println!(
                            "{}",
                            style(format!("Warning: failed to load session messages: {}", e))
                                .yellow()
                        ),
                    }
                } else {
                    println!(
                        "{}",
                        style(format!("Warning: session '{}' not found in history.", r_id))
                            .yellow()
                    );
                }
            }
            Err(e) => println!(
                "{}",
                style(format!("Warning: failed to list sessions: {}", e)).yellow()
            ),
        }
    }
    // Wire up metrics using the session ID
    let metrics_collector = metrics::MetricsCollector::new(&engine.session.id);
    engine = engine.with_metrics(metrics_collector);

    // Print combined startup banner with all session details in a single card
    let memory_size = engine.memory.as_ref().map(|m| m.size()).unwrap_or(0);
    print_banner(
        &app_config,
        memory_size,
        engine.context.budget.model_window,
        &registered_skills,
        &registered_mcps,
    );

    let earlier: Vec<String> = engine
        .global_messages
        .iter()
        .filter_map(context::user_input)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .collect();
    let mut editor = Editor::new(earlier);
    // Messages typed during a turn that ended before the model could read them.
    let mut waiting = std::collections::VecDeque::<String>::new();

    loop {
        let msg_tokens: usize = engine
            .global_messages
            .iter()
            .map(context::TokenEstimator::estimate_message)
            .sum();
        let budget = &engine.context.budget;
        let total_used = msg_tokens + budget.system_prompt_tokens + budget.tool_descriptor_tokens;
        let pct = (total_used as f64 / budget.model_window as f64) * 100.0;

        let pct_color = if pct > 85.0 {
            style(format!("{:.1}%", pct)).red().bold()
        } else if pct > 70.0 {
            style(format!("{:.1}%", pct)).yellow().bold()
        } else {
            style(format!("{:.1}%", pct)).color256(150)
        };

        let auto_badge = if crate::cli::helpers::is_auto_approve() {
            format!(" {}", style("[auto]").yellow().bold())
        } else {
            String::new()
        };
        let prompt = format!(
            "{} {}{} {} {} ",
            style("◆").cyan(),
            style("helix").white().bold(),
            auto_badge,
            style(format!("(ctx: {pct_color})")).dimmed(),
            style("›").blue().bold()
        );
        println!();
        let input = if let Some(text) = waiting.pop_front() {
            editor.remember(&text);
            Ok(Input::Text(text))
        } else {
            editor
                .read(&prompt, |typed| {
                    let mut found = get_matching_commands_inline(typed, &app_config);
                    for (name, _) in &mut found {
                        let takes_argument = [
                            "/resume",
                            "/use",
                            "/memory",
                            "/ontology",
                            "/thinking",
                            "/auto",
                        ];
                        if takes_argument.contains(&name.as_str()) {
                            name.push(' ');
                        }
                    }
                    found
                })
                .await
        };
        let input = match input {
            Ok(Input::Text(text)) => text,
            Ok(Input::Exit) | Err(_) => {
                generate_and_save_reflection(&mut engine).await;
                exit_gracefully(&engine, start_time);
            }
        };
        let trimmed = input.as_str();
        // A path such as /home/me/x is not a command.
        let is_command = trimmed.starts_with('/')
            && !trimmed[1..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .contains('/');
        let is_swarm = trimmed.starts_with("/swarm ");
        if is_command && !is_swarm {
            println!("{prompt}{trimmed}");
        }

        match trimmed {
            "exit" | "quit" | "/exit" | "/quit" => {
                generate_and_save_reflection(&mut engine).await;
                exit_gracefully(&engine, start_time);
            }
            "/help" => {
                print_help();
                continue;
            }
            "/clear" => {
                let msgs = engine.global_messages.clone();
                let session_id = engine.session.id.clone();
                let config = app_config.clone();
                let memory_dir = data_dir.clone().join("memory");
                tokio::spawn(async move {
                    let model = build_model(&config);
                    let mut memory = memory::HelixMemoryEngine::new(&memory_dir).ok();
                    let saved =
                        save_session_summary(model.as_ref(), memory.as_mut(), &msgs, &session_id)
                            .await;
                    if let Err(e) = saved {
                        tracing::warn!("Could not save a session summary: {e:#}");
                    }
                });
                engine.global_messages.clear();
                println!("{}", style("✔ Context cleared.").green());
                continue;
            }
            "/forget" | "/purge" => {
                if let Some(user_idx) = engine
                    .global_messages
                    .iter()
                    .rposition(|m| context::user_input(m).is_some())
                {
                    engine.global_messages.truncate(user_idx);
                }

                let session_res = engine.session.forget_last_turn();

                let memory_res = if let Some(ref mut memory_engine) = engine.memory
                    && let Ok(workspace_dir) = std::env::current_dir()
                {
                    let workspace_str = workspace_dir.to_string_lossy().to_string();
                    memory_engine.delete_last_memory(&workspace_str)
                } else {
                    Ok(false)
                };

                let msg = match (session_res, memory_res) {
                    (Ok(true), Ok(true)) => {
                        "✔ Last turn removed from active history, session file, and semantic memory database."
                    }
                    (Ok(true), _) => "✔ Last turn removed from active history and session file.",
                    (_, Ok(true)) => {
                        "✔ Last turn removed from active history and semantic memory database."
                    }
                    _ => "✔ Last turn removed from active history.",
                };
                println!("{}", style(msg).green());
                continue;
            }
            "/undo" => {
                undo_last_turn(&mut engine);
                continue;
            }
            "/verify" => {
                println!("  {}", "Running the project's tests...".dimmed());
                match engine.verify_now().await {
                    Ok(result) if result.passed => {
                        println!("  {} {}", "✔ passed:".green(), result.command);
                    }
                    Ok(result) => {
                        println!("  {} {}\n", "✘ failed:".red(), result.command);
                        println!("{}\n", result.output);
                        println!("  {}", "Ask Helix to fix this to continue.".dimmed());
                    }
                    Err(e) => println!("  {}", format!("{e:#}").yellow()),
                }
                continue;
            }
            "/swarm" => {
                println!("  Usage: /swarm <goal>   splits a large task among parallel agents");
                continue;
            }
            "/permissions" => {
                print_permissions();
                continue;
            }
            "/permissions clear" => {
                policy::clear_session_grants();
                println!(
                    "{}",
                    style("✔ Approvals given this session were dropped.").green()
                );
                continue;
            }
            "/status" => {
                let memory_size = engine.memory.as_ref().map(|m| m.size()).unwrap_or(0);
                let active_skills_list = {
                    let state = engine.dynamic_registry.lock().unwrap();
                    let mut list = state.active_skills.iter().cloned().collect::<Vec<_>>();
                    list.sort();
                    list
                };
                print_status_card(
                    &engine.session.id,
                    engine.model.model_name(),
                    memory_size,
                    &active_skills_list,
                );

                let budget = &engine.context.budget;
                let msg_tokens: usize = engine
                    .global_messages
                    .iter()
                    .map(context::TokenEstimator::estimate_message)
                    .sum();
                let system_tokens = budget.system_prompt_tokens;
                let tool_tokens = budget.tool_descriptor_tokens;
                let headroom = budget.response_headroom;
                let total_used = msg_tokens + system_tokens + tool_tokens;
                let total_capacity = budget.model_window;
                let remaining = total_capacity
                    .saturating_sub(total_used)
                    .saturating_sub(headroom);

                println!(
                    "\n  {}",
                    style("CONTEXT WINDOW BUDGET").bold().color256(111)
                );
                println!("  {}", style("─".repeat(50)).color256(240));
                println!(
                    "  {:20}: {} tokens",
                    style("Total Model Window").color256(244),
                    style(total_capacity).color256(117)
                );
                println!(
                    "  {:20}: {} tokens",
                    style("System Prompt Cost").color256(244),
                    style(system_tokens).color256(243)
                );
                println!(
                    "  {:20}: {} tokens",
                    style("Tool Definitions").color256(244),
                    style(tool_tokens).color256(243)
                );
                println!(
                    "  {:20}: {} tokens ({} messages)",
                    style("Active Chat History").color256(244),
                    style(msg_tokens).color256(117),
                    engine.global_messages.len()
                );
                println!(
                    "  {:20}: {} tokens",
                    style("Response Headroom").color256(244),
                    style(headroom).color256(243)
                );
                println!(
                    "  {:20}: {} tokens",
                    style("Remaining Headroom").color256(244),
                    if remaining > 1000 {
                        style(remaining).green().bold()
                    } else {
                        style(remaining).red().bold()
                    }
                );

                let pct = (total_used as f64 / total_capacity as f64) * 100.0;
                let width = 25;
                let filled = ((pct / 100.0) * width as f64).round() as usize;
                let filled = filled.min(width);
                let empty = width - filled;
                let bar_color = if pct > 85.0 {
                    style("█".repeat(filled)).red()
                } else if pct > 70.0 {
                    style("█".repeat(filled)).yellow()
                } else {
                    style("█".repeat(filled)).color256(150)
                };
                let bar = format!("{}{}", bar_color, style("░".repeat(empty)).color256(239));
                println!(
                    "  {:20}: [{}] {:.1}% used",
                    style("Utilization").color256(244),
                    bar,
                    pct
                );

                let omitted_turns = count_omitted_turns(&engine.global_messages);
                let compaction_events = if let Some(ref m) = engine.metrics {
                    m.turns().iter().filter(|t| t.compaction_fired).count()
                } else {
                    0
                };

                println!(
                    "\n  {}",
                    style("CONTEXT COMPACTION SUMMARY").bold().color256(111)
                );
                println!("  {}", style("─".repeat(50)).color256(240));
                println!(
                    "  {:20}: {} triggered",
                    style("Compaction Events").color256(244),
                    style(compaction_events).color256(117)
                );
                println!(
                    "  {:20}: {} intermediate turns discarded",
                    style("Omitted History").color256(244),
                    style(omitted_turns).color256(203)
                );

                if let Some(ref m) = engine.metrics {
                    let summary = m.summary();
                    println!(
                        "\n  {}",
                        style("OPTIMIZATION & HEALER METRICS").bold().color256(111)
                    );
                    println!("  {}", style("─".repeat(50)).color256(240));
                    println!(
                        "  {:20}: {}",
                        style("Total Session Turns").color256(244),
                        style(summary.turn_count).color256(117)
                    );
                    println!(
                        "  {:20}: {}",
                        style("Total Healer Retries").color256(244),
                        style(summary.total_healer_retries).color256(117)
                    );
                    let success_rate = (1.0 - summary.error_rate) * 100.0;
                    let usage = summary.total_usage;
                    println!(
                        "  {:20}: {} in ({} cached), {} out",
                        style("Tokens Used").color256(244),
                        style(usage.input).color256(117),
                        usage.cached,
                        style(usage.output).color256(117)
                    );
                    println!(
                        "  {:20}: {:.1}%",
                        style("Turn Success Rate").color256(244),
                        style(success_rate).color256(150)
                    );
                }
                println!();

                continue;
            }
            "/clear_memory" | "/clear_memories" => {
                println!(
                    "{}",
                    style("💡 Hint: /clear_memory is deprecated. Use `/memory --clear` instead.")
                        .yellow()
                );
                if let Some(ref mut memory_engine) = engine.memory
                    && let Ok(workspace_dir) = std::env::current_dir()
                {
                    let workspace_str = workspace_dir.to_string_lossy().to_string();
                    match memory_engine.clear_workspace(&workspace_str) {
                        Ok(()) => println!(
                            "{}",
                            style("✔ Workspace memory cleared successfully.").green()
                        ),
                        Err(e) => println!("✘ Error: {}", e),
                    }
                }
                continue;
            }
            _ => {}
        }

        // Unified /memory command
        if trimmed.starts_with("/memory") || trimmed.starts_with("/memories") {
            let is_deprecated = trimmed.starts_with("/memories");
            let raw_arg = if is_deprecated {
                trimmed.strip_prefix("/memories").unwrap().trim()
            } else {
                trimmed.strip_prefix("/memory").unwrap().trim()
            };

            if is_deprecated {
                println!(
                    "{}",
                    style("💡 Hint: /memories is deprecated. Use `/memory [query]` instead.")
                        .yellow()
                );
            }

            if let Some(ref mut memory_engine) = engine.memory
                && let Ok(workspace_dir) = std::env::current_dir()
            {
                let workspace_str = workspace_dir.to_string_lossy().to_string();
                if raw_arg == "--clear" {
                    match memory_engine.clear_workspace(&workspace_str) {
                        Ok(()) => println!(
                            "{}",
                            style("✔ Workspace memory cleared successfully.").green()
                        ),
                        Err(e) => println!("✘ Error: {}", e),
                    }
                } else if raw_arg.is_empty() {
                    println!("\n{}", style("Recent memories for this workspace:").bold());
                    let query_res = (|| -> Result<()> {
                        let mut stmt = memory_engine.db.prepare(
                                "SELECT text, created_at FROM memory_metadata WHERE workspace_path = ? ORDER BY id DESC LIMIT 5"
                            )?;
                        let mut rows = stmt.query([&workspace_str])?;
                        let mut count = 0;
                        while let Some(row) = rows.next()? {
                            let text: String = row.get::<_, String>(0)?;
                            let created_at: String = row.get::<_, String>(1)?;
                            println!(
                                "  {} [{}]",
                                style(text.replace('\n', " ↵ ")).cyan(),
                                style(created_at).dim()
                            );
                            count += 1;
                        }
                        if count == 0 {
                            println!("  No memories recorded yet.");
                        }
                        Ok(())
                    })();
                    if let Err(e) = query_res {
                        println!("✘ Error: {}", e);
                    }
                } else {
                    println!("\nSearching memories for '{}'...", raw_arg);
                    match memory_engine.search(raw_arg, &workspace_str, 5) {
                        Ok(matches) => {
                            if matches.is_empty() {
                                println!("  No matches found.");
                            } else {
                                for m in matches {
                                    let file_info = m
                                        .file_path
                                        .as_ref()
                                        .map(|p| format!(" (file: {})", p))
                                        .unwrap_or_default();
                                    println!(
                                        "  {}{} [similarity: {:.2}]",
                                        style(m.text.replace('\n', " ↵ ")).cyan(),
                                        file_info,
                                        m.score
                                    );
                                }
                            }
                        }
                        Err(e) => println!("✘ Error searching: {}", e),
                    }
                }
            }
            continue;
        }

        // ── /config ───────────────────────────────────────────
        if trimmed == "/config" {
            // Disable bracketed paste mode during setup
            print!("\x1b[?2004l");
            let _ = io::stdout().flush();

            match config::interactive_setup(Some(app_config.clone())) {
                Ok(new_config) => {
                    app_config = new_config.clone();
                    sandbox.set_mode(app_config.sandbox_mode);
                    policy::set_config_rules(app_config.permissions.clone());
                    system_prompt = prompt::build(
                        prompt::Surface::Terminal,
                        app_config.sandbox_mode,
                        &workspace,
                    );
                    let new_context = build_context(
                        &new_config,
                        &system_prompt,
                        &engine.tools.descriptors(),
                        &lookup_client,
                    )
                    .await;
                    engine.update_model(build_model(&new_config), new_context);
                    println!(
                        "{}",
                        style(format!(
                            "✔ Switched to {} / {}",
                            app_config.active_provider, app_config.active_model
                        ))
                        .green()
                    );
                }
                Err(_) => {
                    println!(
                        "\n{}",
                        style("Configuration cancelled. Returning to chat.").yellow()
                    );
                }
            }

            // Re-enable bracketed paste mode
            print!("\x1b[?2004h");
            let _ = io::stdout().flush();
            continue;
        }

        // ── /providers ────────────────────────────────────────
        if trimmed == "/providers" {
            println!("\n{}", style("Saved providers:").bold());
            for p in &app_config.providers {
                let active = if p.name == app_config.active_provider {
                    " ◀ active"
                } else {
                    ""
                };
                println!("  {}{}", style(p).cyan(), style(active).green().bold());
            }
            continue;
        }

        // ── /use <name> [model] ───────────────────────────────
        if let Some(rest) = trimmed.strip_prefix("/use ") {
            let rest = rest.trim();
            let mut matched_provider = None;

            // Build candidate names including "auto", sorted by length descending
            let mut provider_names = vec!["auto".to_string()];
            provider_names.extend(app_config.providers.iter().map(|p| p.name.clone()));
            provider_names.sort_by_key(|b| std::cmp::Reverse(b.len()));

            for cand in provider_names {
                let cand_len = cand.len();
                if rest.len() >= cand_len && rest[..cand_len].eq_ignore_ascii_case(&cand) {
                    if rest.len() == cand_len {
                        matched_provider = Some((cand, None));
                        break;
                    } else if rest.as_bytes()[cand_len] == b' ' {
                        let model = rest[cand_len..].trim();
                        let model_opt = if model.is_empty() {
                            None
                        } else {
                            Some(model.to_string())
                        };
                        matched_provider = Some((cand, model_opt));
                        break;
                    }
                }
            }

            if let Some((provider_name, model_override)) = matched_provider {
                match config::switch_provider(
                    &mut app_config,
                    &provider_name,
                    model_override.as_deref(),
                ) {
                    Ok(()) => {
                        sandbox.set_mode(app_config.sandbox_mode);
                        let new_context = build_context(
                            &app_config,
                            &system_prompt,
                            &engine.tools.descriptors(),
                            &lookup_client,
                        )
                        .await;
                        engine.update_model(build_model(&app_config), new_context);
                        println!(
                            "{}",
                            style(format!(
                                "✔ Switched to {} / {}",
                                app_config.active_provider, app_config.active_model
                            ))
                            .green()
                        );
                    }
                    Err(e) => println!("{}", style(format!("✘ {}", e)).red()),
                }
            } else {
                // Treat the entire string as a model override for the active provider
                if !rest.is_empty() {
                    let active_p = app_config.active_provider.clone();
                    match config::switch_provider(&mut app_config, &active_p, Some(rest)) {
                        Ok(()) => {
                            sandbox.set_mode(app_config.sandbox_mode);
                            let new_context = build_context(
                                &app_config,
                                &system_prompt,
                                &engine.tools.descriptors(),
                                &lookup_client,
                            )
                            .await;
                            engine.update_model(build_model(&app_config), new_context);
                            println!(
                                "{}",
                                style(format!(
                                    "✔ Switched model to '{}' on active provider '{}'",
                                    app_config.active_model, app_config.active_provider
                                ))
                                .green()
                            );
                        }
                        Err(e) => println!("{}", style(format!("✘ {}", e)).red()),
                    }
                } else {
                    println!(
                        "{}",
                        style("✘ Usage: /use <provider> [model] OR /use <model>").red()
                    );
                }
            }
            continue;
        }

        // ── /telemetry | /trace ───────────────────────────────
        if trimmed == "/telemetry"
            || trimmed == "/trace"
            || trimmed == "/tracing"
            || trimmed.starts_with("/telemetry ")
            || trimmed.starts_with("/trace ")
            || trimmed.starts_with("/tracing ")
        {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let subcmd = parts.get(1).copied().unwrap_or("");

            match subcmd {
                "on" | "enable" => {
                    let existing_token = app_config
                        .logfire_token
                        .clone()
                        .or_else(|| std::env::var("LOGFIRE_TOKEN").ok());

                    if let Some(tok) = existing_token {
                        if let Some(mgr) = crate::core::TelemetryManager::global() {
                            match mgr.enable(&tok) {
                                Ok(()) => {
                                    app_config.enable_telemetry = true;
                                    let _ = app_config.save();
                                    println!(
                                        "{}",
                                        style("✔ Telemetry enabled using saved Logfire token. Traces will be collected.")
                                            .green()
                                    );
                                }
                                Err(e) => {
                                    println!(
                                        "{}",
                                        style(format!("✘ Failed to enable telemetry: {}", e)).red()
                                    );
                                }
                            }
                        }
                    } else {
                        println!(
                            "{}",
                            style(
                                "Logfire telemetry requires an API write token for the first time."
                            )
                            .yellow()
                        );
                        print!("Enter your Logfire token (or press Enter to cancel): ");
                        let _ = io::stdout().flush();
                        let mut line = String::new();
                        let _ = io::stdin().read_line(&mut line);
                        let token_input = line.trim();

                        if !token_input.is_empty() {
                            if let Some(mgr) = crate::core::TelemetryManager::global() {
                                match mgr.enable(token_input) {
                                    Ok(()) => {
                                        app_config.logfire_token = Some(token_input.to_string());
                                        app_config.enable_telemetry = true;
                                        let _ = app_config.save();
                                        println!(
                                            "{}",
                                            style("✔ Logfire token saved to config. Telemetry is now enabled.")
                                                .green()
                                        );
                                    }
                                    Err(e) => {
                                        println!(
                                            "{}",
                                            style(format!("✘ Failed to initialize Logfire: {}", e))
                                                .red()
                                        );
                                    }
                                }
                            }
                        } else {
                            println!(
                                "{}",
                                style("Telemetry remains disabled (token is required).").yellow()
                            );
                        }
                    }
                }
                "off" | "disable" => {
                    if let Some(mgr) = crate::core::TelemetryManager::global() {
                        let _ = mgr.disable();
                    }
                    app_config.enable_telemetry = false;
                    let _ = app_config.save();
                    println!("{}", style("✔ Telemetry disabled.").yellow());
                }
                "token" => {
                    let new_tok = parts.get(2).copied().unwrap_or("");
                    let token_val = if new_tok.is_empty() {
                        print!("Enter new Logfire token: ");
                        let _ = io::stdout().flush();
                        let mut line = String::new();
                        let _ = io::stdin().read_line(&mut line);
                        line.trim().to_string()
                    } else {
                        new_tok.to_string()
                    };

                    if !token_val.is_empty() {
                        app_config.logfire_token = Some(token_val.clone());
                        if app_config.enable_telemetry
                            && let Some(mgr) = crate::core::TelemetryManager::global()
                        {
                            let _ = mgr.enable(&token_val);
                        }
                        let _ = app_config.save();
                        println!(
                            "{}",
                            style("✔ Logfire token updated and persisted in config.").green()
                        );
                    } else {
                        println!("{}", style("Token unchanged.").yellow());
                    }
                }
                _ => {
                    let is_active = crate::core::TelemetryManager::global()
                        .map(|t| t.is_enabled())
                        .unwrap_or(app_config.enable_telemetry);

                    let token_hint = if let Some(ref t) = app_config.logfire_token {
                        if t.len() > 8 {
                            format!("saved ({}***{})", &t[..4], &t[t.len() - 4..])
                        } else {
                            "saved (***)".to_string()
                        }
                    } else if std::env::var("LOGFIRE_TOKEN").is_ok() {
                        "from env LOGFIRE_TOKEN".to_string()
                    } else {
                        "not set".to_string()
                    };

                    println!("\n  {}", style("LOGFIRE TELEMETRY & TRACING").bold().cyan());
                    println!("  {}", style("─".repeat(50)).color256(240));
                    println!(
                        "  {:20}: {}",
                        style("Telemetry Status").color256(244),
                        if is_active {
                            style("Enabled (exporting to Logfire)").green().bold()
                        } else {
                            style("Disabled").yellow()
                        }
                    );
                    println!(
                        "  {:20}: {}",
                        style("Logfire Token").color256(244),
                        style(token_hint).color256(117)
                    );
                    println!("\n  {}", style("Commands:").bold());
                    println!(
                        "    /telemetry on            - Enable telemetry (prompts for token if not set)"
                    );
                    println!("    /telemetry off           - Disable telemetry");
                    println!("    /telemetry token <token> - Update saved Logfire token");
                    println!();
                }
            }
            continue;
        }

        // ── /sessions ─────────────────────────────────────────
        if trimmed == "/sessions" {
            match persistence::list_sessions() {
                Ok(sessions) if sessions.is_empty() => println!("No saved sessions."),
                Ok(sessions) => {
                    use comfy_table::presets::NOTHING;
                    use comfy_table::{Cell, ColumnConstraint, Table, Width};
                    use owo_colors::OwoColorize;

                    println!("\n  {}", "Recent sessions (newest first):".cyan().bold());
                    println!("  {}", "─".repeat(50).dimmed());

                    let mut table = Table::new();
                    table.load_preset(NOTHING);
                    table.set_width(80);
                    table.set_constraints(vec![
                        ColumnConstraint::Absolute(Width::Fixed(40)),
                        ColumnConstraint::Absolute(Width::Fixed(15)),
                        ColumnConstraint::Absolute(Width::Fixed(25)),
                    ]);

                    table.add_row(vec![
                        Cell::new("SESSION ID")
                            .fg(comfy_table::Color::DarkGrey)
                            .add_attribute(comfy_table::Attribute::Bold),
                        Cell::new("EVENTS")
                            .fg(comfy_table::Color::DarkGrey)
                            .add_attribute(comfy_table::Attribute::Bold),
                        Cell::new("LAST ACTIVE")
                            .fg(comfy_table::Color::DarkGrey)
                            .add_attribute(comfy_table::Attribute::Bold),
                    ]);

                    for s in sessions.iter().take(15) {
                        table.add_row(vec![
                            Cell::new(&s.id).fg(comfy_table::Color::Cyan),
                            Cell::new(s.event_count.to_string()).fg(comfy_table::Color::White),
                            Cell::new(s.modified_at.format("%Y-%m-%d %H:%M").to_string())
                                .fg(comfy_table::Color::White),
                        ]);
                    }
                    println!("{table}");
                    println!("  Use {} to load one.\n", "/resume <id>".yellow());
                }
                Err(e) => println!("{}", style(format!("❌ {}", e)).red()),
            }
            continue;
        }

        // ── /resume [id] ──────────────────────────────────────
        if trimmed == "/resume" || trimmed.starts_with("/resume ") {
            let id = trimmed.strip_prefix("/resume").unwrap_or("").trim();
            if id.is_empty() {
                match persistence::list_sessions() {
                    Ok(sessions) => {
                        if sessions.is_empty() {
                            println!("{}", style("No saved sessions found.").yellow());
                        } else {
                            println!(
                                "\n  {}",
                                style("Recent sessions (newest first):").cyan().bold()
                            );
                            println!("  {}", style("─".repeat(50)).dimmed());
                            for s in sessions.iter().take(3) {
                                println!(
                                    "    {}  —  {} events, last active: {}",
                                    style(&s.id).cyan(),
                                    style(s.event_count).white(),
                                    style(s.modified_at.format("%Y-%m-%d %H:%M")).dimmed()
                                );
                            }
                            println!("\n  Use {} to load one.\n", "/resume <id>".yellow());
                        }
                    }
                    Err(e) => println!("{}", style(format!("✘ {}", e)).red()),
                }
                continue;
            }

            match persistence::list_sessions() {
                Ok(sessions) => {
                    if let Some(meta) = sessions.into_iter().find(|s| s.id == id) {
                        match persistence::Session::load_messages(&meta.path) {
                            Ok(msgs) => {
                                engine.global_messages = msgs;
                                engine.session.id = id.to_string();
                                engine.session.path = meta.path.clone();
                                if let Some(ref mut m) = engine.metrics {
                                    m.session_id = id.to_string();
                                }
                                println!(
                                    "{}",
                                    style(format!(
                                        "✔ Resumed '{}' ({} messages).",
                                        id,
                                        engine.global_messages.len()
                                    ))
                                    .green()
                                );
                                if !engine.global_messages.is_empty() {
                                    println!();
                                    print_history(&engine.global_messages);
                                }
                            }
                            Err(e) => println!("{}", style(format!("✘ {}", e)).red()),
                        }
                    } else {
                        println!(
                            "{}",
                            style(format!(
                                "✘ Session '{}' not found. Run /sessions to list.",
                                id
                            ))
                            .red()
                        );
                    }
                }
                Err(e) => println!("{}", style(format!("✘ {}", e)).red()),
            }
            continue;
        }

        // ── /thinking [level] ──────────────────────────────────
        if trimmed == "/thinking" || trimmed.starts_with("/thinking ") {
            let arg = trimmed.strip_prefix("/thinking").unwrap_or("").trim();
            if arg.is_empty() {
                let current = app_config.thinking_level.as_deref().unwrap_or("default");
                println!(
                    "\n  {}\n  {}",
                    style("REASONING EFFORT & THINKING BUDGET").bold().cyan(),
                    style("─".repeat(50)).color256(240)
                );
                println!(
                    "  Current thinking level: {}",
                    style(current).green().bold()
                );
                println!("\n  Usage:");
                println!("    {} {}", "/thinking".yellow(), "<level>".cyan());
                println!("\n  Available Levels:");
                println!(
                    "    {:22}  {}",
                    style("low, medium, high").cyan(),
                    "qualitative reasoning effort (OpenAI o1/o3-mini)"
                );
                println!(
                    "    {:22}  {}",
                    style("<integer> (e.g. 2048)").cyan(),
                    "exact thinking token budget (Claude 3.7 / DeepSeek R1)"
                );
                println!(
                    "    {:22}  {}",
                    style("off, disabled").cyan(),
                    "turn off thinking block to save cost & latency"
                );
                println!();
            } else {
                let level = match arg.to_lowercase().as_str() {
                    "low" | "medium" | "high" | "off" | "disabled" => {
                        if arg.to_lowercase() == "off" || arg.to_lowercase() == "disabled" {
                            Some("off".to_string())
                        } else {
                            Some(arg.to_lowercase())
                        }
                    }
                    other => {
                        if other.parse::<u64>().is_ok() {
                            Some(arg.to_string())
                        } else {
                            println!("{}", style("✘ Invalid level. Allowed: low, medium, high, off, disabled, or an integer budget (e.g., 2048)").red());
                            continue;
                        }
                    }
                };

                app_config.thinking_level = level.clone();
                let _ = app_config.save();

                // Hot update the adapter config as well!
                engine.model.set_thinking_level(level.clone());

                let desc = level.as_deref().unwrap_or("default");
                println!(
                    "{}",
                    style(format!("✔ Thinking level set to: {}", desc)).green()
                );
            }
            continue;
        }

        // ── /auto [on|off|toggle|status] ──────────────────────
        if trimmed == "/auto" || trimmed.starts_with("/auto ") {
            let arg = trimmed
                .strip_prefix("/auto")
                .unwrap_or("")
                .trim()
                .to_lowercase();
            match arg.as_str() {
                "on" | "enable" | "true" => {
                    crate::cli::helpers::set_auto_approve(true);
                    println!(
                        "\n  {} Autonomous execution {}. Tools will execute without confirmation prompts.\n",
                        style("⚡").yellow().bold(),
                        style("ENABLED").yellow().bold()
                    );
                }
                "off" | "disable" | "false" => {
                    crate::cli::helpers::set_auto_approve(false);
                    println!(
                        "\n  {} Autonomous execution {}. Modifying tools will prompt for confirmation.\n",
                        style("✔").green().bold(),
                        style("DISABLED").green().bold()
                    );
                }
                "toggle" => {
                    let next = !crate::cli::helpers::is_auto_approve();
                    crate::cli::helpers::set_auto_approve(next);
                    if next {
                        println!(
                            "\n  {} Autonomous execution {}. Tools will execute without confirmation prompts.\n",
                            style("⚡").yellow().bold(),
                            style("ENABLED").yellow().bold()
                        );
                    } else {
                        println!(
                            "\n  {} Autonomous execution {}. Modifying tools will prompt for confirmation.\n",
                            style("✔").green().bold(),
                            style("DISABLED").green().bold()
                        );
                    }
                }
                "" | "status" => {
                    let active = crate::cli::helpers::is_auto_approve();
                    println!(
                        "\n  {}\n  {}",
                        style("EXECUTION MODE").bold().cyan(),
                        style("─".repeat(50)).color256(240)
                    );
                    if active {
                        println!(
                            "  Current mode: {} (auto-approve ON)",
                            style("Autonomous").yellow().bold()
                        );
                    } else {
                        println!(
                            "  Current mode: {} (prompts before mutating actions)",
                            style("Interactive").green().bold()
                        );
                    }
                    println!("\n  Usage:");
                    println!("    /auto on      - Enable autonomous execution (skip prompts)");
                    println!("    /auto off     - Return to interactive confirmation mode");
                    println!("    /auto toggle  - Flip current execution mode\n");
                }
                _ => {
                    println!(
                        "\n  {}\n",
                        style("✘ Usage: /auto [on|off|toggle|status]").red()
                    );
                }
            }
            continue;
        }

        // ── /ontology [subcommand] ────────────────────────────
        if trimmed == "/ontology" || trimmed.starts_with("/ontology ") {
            let arg = trimmed.strip_prefix("/ontology").unwrap_or("").trim();
            let ws = std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| "global".to_string());
            let Some(ref mem) = engine.memory else {
                println!(
                    "\n  {}\n",
                    style("✘ Local memory/ontology store is not active.").red()
                );
                continue;
            };
            let mut parts = arg.splitn(2, ' ');
            let sub = parts.next().unwrap_or("").trim().to_lowercase();
            let rest = parts.next().unwrap_or("").trim();

            match sub.as_str() {
                "" | "list" => {
                    let s = crate::memory::ontology::stats(&mem.db);
                    println!(
                        "\n  {} ({} entities, {} pinned, {} active relations)\n  {}",
                        style("LOCAL USER & WORKSPACE ONTOLOGY").bold().cyan(),
                        s.entities,
                        s.pinned_entities,
                        s.active_relations,
                        style("─".repeat(58)).color256(240)
                    );
                    let entities = crate::memory::ontology::list_entities(&mem.db, Some(&ws))
                        .unwrap_or_default();
                    if entities.is_empty() {
                        println!("  {}", style("No ontology entries yet.").dimmed());
                    } else {
                        for e in entities {
                            let pin = if e.pinned { " [PINNED]" } else { "" };
                            println!(
                                "  • [{}]{} {} — {} ({}%, {})",
                                style(&e.kind).cyan(),
                                style(pin).yellow().bold(),
                                style(&e.name).white().bold(),
                                e.summary,
                                e.confidence_pct,
                                e.source_type
                            );
                        }
                    }
                    let rels =
                        crate::memory::ontology::list_relations(&mem.db, false).unwrap_or_default();
                    if !rels.is_empty() {
                        println!("\n  {}", style("Active Relations:").bold().white());
                        for r in rels {
                            println!(
                                "  • {} —[{}]→ {}",
                                style(&r.src_name).white(),
                                style(&r.relation).cyan(),
                                style(&r.dst_name).white()
                            );
                        }
                    }
                    println!("\n  {}", style("Usage:").dimmed());
                    println!("    /ontology add <kind> <name> <summary>");
                    println!("    /ontology link <src> <relation> <dst>");
                    println!("    /ontology pin <name> | unpin <name> | forget <name> | clear\n");
                }
                "add" => {
                    let add_parts: Vec<&str> = rest.splitn(3, ' ').collect();
                    if add_parts.len() < 3 {
                        println!(
                            "\n  {}\n",
                            style("✘ Usage: /ontology add <kind> <name> <summary>").red()
                        );
                    } else {
                        match crate::memory::ontology::upsert_entity(
                            &mem.db,
                            add_parts[0],
                            add_parts[1],
                            add_parts[2],
                            &ws,
                            100,
                            "explicit",
                            false,
                        ) {
                            Ok(_) => println!(
                                "\n  {} Saved ontology entity '{}' ({}).\n",
                                style("✔").green().bold(),
                                add_parts[1],
                                add_parts[0]
                            ),
                            Err(e) => println!("\n  {}\n", style(format!("✘ {}", e)).red()),
                        }
                    }
                }
                "link" => {
                    let link_parts: Vec<&str> = rest.splitn(3, ' ').collect();
                    if link_parts.len() < 3 {
                        println!(
                            "\n  {}\n",
                            style("✘ Usage: /ontology link <src> <relation> <dst>").red()
                        );
                    } else {
                        match crate::memory::ontology::add_relation(
                            &mem.db,
                            link_parts[0],
                            link_parts[1],
                            link_parts[2],
                            &ws,
                            Some("User-defined via /ontology link"),
                            Some(&engine.session.id),
                            true,
                        ) {
                            Ok(_) => println!(
                                "\n  {} Linked {} —[{}]→ {}.\n",
                                style("✔").green().bold(),
                                link_parts[0],
                                link_parts[1],
                                link_parts[2]
                            ),
                            Err(e) => println!("\n  {}\n", style(format!("✘ {}", e)).red()),
                        }
                    }
                }
                "pin" | "unpin" => {
                    let pinned = sub == "pin";
                    if rest.is_empty() {
                        println!(
                            "\n  {}\n",
                            style(format!("✘ Usage: /ontology {} <name>", sub)).red()
                        );
                    } else if crate::memory::ontology::set_pinned(&mem.db, rest, pinned)
                        .unwrap_or(false)
                    {
                        println!(
                            "\n  {} Entity '{}' {}.\n",
                            style("✔").green().bold(),
                            rest,
                            if pinned { "pinned" } else { "unpinned" }
                        );
                    } else {
                        println!(
                            "\n  {}\n",
                            style(format!("✘ Entity '{}' not found.", rest)).red()
                        );
                    }
                }
                "forget" => {
                    if rest.is_empty() {
                        println!("\n  {}\n", style("✘ Usage: /ontology forget <name>").red());
                    } else if crate::memory::ontology::forget_entity(&mem.db, rest).unwrap_or(false)
                    {
                        println!(
                            "\n  {} Forgot ontology entity '{}'.\n",
                            style("✔").green().bold(),
                            rest
                        );
                    } else {
                        println!(
                            "\n  {}\n",
                            style(format!("✘ Entity '{}' not found.", rest)).red()
                        );
                    }
                }
                "clear" => {
                    if let Err(e) = crate::memory::ontology::clear_all(&mem.db) {
                        println!("\n  {}\n", style(format!("✘ {}", e)).red());
                    } else {
                        println!(
                            "\n  {} Cleared all ontology entities and relations.\n",
                            style("✔").green().bold()
                        );
                    }
                }
                _ => {
                    println!(
                        "\n  {}\n",
                        style("✘ Unknown subcommand. Usage: /ontology [list|add|link|pin|unpin|forget|clear]").red()
                    );
                }
            }
            continue;
        }

        // ── /mcp ──────────────────────────────────────────────
        if trimmed == "/mcp" || trimmed.starts_with("/mcp ") {
            println!(
                "\n  {}\n  {}",
                style("MCP SERVER & TOOL STATUS").bold().cyan(),
                style("─".repeat(50)).color256(240)
            );
            println!(
                "  Config path: {}",
                style(active_mcp_path.display()).dimmed()
            );
            if _mcp_registry.statuses.is_empty() {
                println!("  {}", style("No MCP servers configured.").dimmed());
            } else {
                for status in &_mcp_registry.statuses {
                    if status.connected {
                        let tools_desc = if status.tool_names.is_empty() {
                            "0 tools".to_string()
                        } else {
                            format!(
                                "{} tool(s): {}",
                                status.tool_names.len(),
                                status.tool_names.join(", ")
                            )
                        };
                        println!(
                            "  {} {} — {}",
                            style("●").green().bold(),
                            style(&status.name).white().bold(),
                            tools_desc
                        );
                    } else {
                        println!(
                            "  {} {} — {}",
                            style("●").red().bold(),
                            style(&status.name).white().bold(),
                            style(status.error.as_deref().unwrap_or("disconnected")).red()
                        );
                    }
                }
            }
            println!();
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }

        if is_command && !is_swarm {
            let matches = get_matching_commands_inline(trimmed, &app_config);
            if trimmed != "/" {
                println!(
                    "\n  {} {}",
                    style("❌ Unknown or incomplete command:").red(),
                    style(trimmed).yellow()
                );
            }

            println!(
                "\n  {}",
                style("SUGGESTED HELIX SYSTEM COMMANDS").cyan().bold()
            );
            println!("  {}", style("─".repeat(50)).dimmed());

            for (cmd, desc) in &matches {
                println!(
                    "    {:22}  {}  {}",
                    style(cmd).cyan(),
                    style("—").color256(240),
                    style(desc).white()
                );
            }
            println!();
            continue;
        }

        let request = match trimmed.strip_prefix("/swarm ") {
            Some(goal) => format!("{}{}", goal.trim(), crate::tools::swarm::REQUEST),
            None => trimmed.to_string(),
        };

        // ── Normal turn with streaming output ─────────────────
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();

        let content_width = get_content_width();

        // Print User Input Box — cool blue/cyan scheme (adapts to terminal theme)
        let user_border = |s: &str| s.blue().to_string();
        let user_header = |s: &str| s.blue().bold().to_string();
        let user_pipe = "│".blue().to_string();

        // Print boxed user input
        let title = "You";
        let dashes_count = content_width.saturating_sub(title.len());
        print!("  ");
        print!("{}", user_border("╭── "));
        print!("{}", user_header(title));
        println!(
            "{}",
            user_border(&format!(" {}╮", "─".repeat(dashes_count)))
        );
        let wrapped_user = wrap_text(trimmed, content_width);
        for line in wrapped_user {
            let expanded_line = line.replace('\t', "    ");
            let padded = format!("  {:width$}  ", expanded_line, width = content_width);
            println!("  {}{}{}", user_pipe, padded, user_pipe);
        }
        println!(
            "  {}",
            user_border(&format!("╰{}╯", "─".repeat(content_width + 4)))
        );

        let (steering, listener) = Steering::start();
        let typed = steering.clone();
        engine.inbox = Some(Box::new(move || {
            let messages = typed.take_queued();
            (!messages.is_empty()).then(|| {
                format!(
                    "The user sent this while you were working. Take it into account and continue:\n{}",
                    messages.join("\n\n")
                )
            })
        }));
        let typed = steering.clone();
        let show_sent = |text: &str| {
            let text = text.replace('\n', " ");
            format!("  {} {}", "› You:".blue().bold(), text)
        };

        // Spawn printer task — handles streaming tokens and interactive spinner
        let printer = tokio::spawn(async move {
            // Assistant Response — warm amber/gold scheme (visually distinct from user box)
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(80));
            let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut frame_idx = 0;
            let mut show_spinner = false;
            let mut spinner_suffix = "thinking...".to_string();
            let thinking_style_fn = |s: &str| s.dimmed().to_string();
            let spinner_style_fn = |s: &str| s.cyan().bold().to_string();

            let start_time = std::time::Instant::now();
            let mut full_response = String::new();
            let mut telemetry_messages = Vec::new();
            let mut stream_tracker = StreamTracker::new(content_width);
            let mut thinking_started = false;

            loop {
                // A prompt owns the terminal; messages wait in the channel.
                while crate::tools::scope::is_prompting() {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                }
                tokio::select! {
                    token_opt = rx.recv() => {
                        match token_opt {
                            Some(token) => {
                                if token == "\x02" {
                                    show_spinner = true;
                                } else if token == "\x03" {
                                    if show_spinner {
                                        print!("\r\x1B[K");
                                        io::stdout().flush().ok();
                                    }
                                    show_spinner = false;
                                } else if token == "\x04" {
                                    show_spinner = false;
                                } else if token == "\x1b[R" {
                                    if stream_tracker.started {
                                        stream_tracker.finish();
                                    }
                                    stream_tracker = StreamTracker::new(content_width);
                                    full_response.clear();
                                    thinking_started = false;
                                } else if token.starts_with("\x1b[S") {
                                    spinner_suffix = token.strip_prefix("\x1b[S").unwrap_or("thinking...").to_string();
                                } else if token.starts_with("\x1b[H") {
                                    let msg = token.strip_prefix("\x1b[H").unwrap_or("").to_string();
                                    if !stream_tracker.started {
                                        if !thinking_started {
                                            println!("  {}", style("▼ Thinking Process").cyan().bold());
                                            thinking_started = true;
                                        }
                                        print!("{}", style(msg).dim());
                                        io::stdout().flush().ok();
                                    } else {
                                        telemetry_messages.push(msg);
                                    }
                                } else if token.starts_with("\x1b[T") {
                                    let msg = token.strip_prefix("\x1b[T").unwrap_or("").to_string();
                                    while crate::tools::scope::is_prompting() {
                                        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                                    }
                                    if !stream_tracker.started {
                                        print!("\r\x1B[K");
                                        println!("{}", msg);
                                        io::stdout().flush().ok();
                                    } else {
                                        telemetry_messages.push(msg);
                                    }
                                } else {
                                    if show_spinner {
                                        print!("\r\x1B[K");
                                        io::stdout().flush().ok();
                                        show_spinner = false;
                                    }
                                    if thinking_started {
                                        println!();
                                        thinking_started = false;
                                    }
                                    stream_tracker.print_token(&token);
                                    full_response.push_str(&token);
                                }
                            }
                            None => {
                                break;
                            }
                        }
                    }
                    _ = interval.tick() => {
                        if !stream_tracker.started && !crate::tools::scope::is_prompting() {
                            for text in typed.take_unshown() {
                                print!("\r\x1B[K");
                                println!("{}", show_sent(&text));
                            }
                        }
                        let draft = typed.draft();
                        if !draft.is_empty() && show_spinner && !crate::tools::scope::is_prompting() {
                            // The end of the text matters most.
                            let hint = "  Enter: send · Esc: clear";
                            let room = (console::Term::stdout().size().1 as usize)
                                .saturating_sub(6 + hint.len())
                                .max(10);
                            let line = draft.replace('\n', " ");
                            let mut start = line.len();
                            let mut width = 0;
                            for (i, c) in line.char_indices().rev() {
                                width += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                                if width > room {
                                    break;
                                }
                                start = i;
                            }
                            print!("\r  {} {}{}\x1B[K", "›".blue().bold(), &line[start..], hint.dimmed());
                            io::stdout().flush().ok();
                        } else if show_spinner && !crate::tools::scope::is_prompting() {
                            let frame = spinner_frames[frame_idx % spinner_frames.len()];
                            let room = console::Term::stdout().size().1.saturating_sub(8) as usize;
                            let status = console::truncate_str(&spinner_suffix, room, "…");
                            print!("\r  {} {} \x1B[K", spinner_style_fn(frame), thinking_style_fn(&status));
                            io::stdout().flush().ok();
                            frame_idx += 1;
                        }
                    }
                }
            }

            // Clear any remaining spinner line
            print!("\r\x1B[K");
            io::stdout().flush().ok();

            // Finish the stream tracker
            stream_tracker.finish();

            let elapsed = start_time.elapsed().as_secs_f32();
            let elapsed_str = format!(" [Elapsed: {:.2}s] ", elapsed);

            let term_height = console::Term::stdout()
                .size_checked()
                .map(|(h, _)| h as usize)
                .unwrap_or(24);
            let is_short_enough = stream_tracker.printed_lines < term_height.saturating_sub(4);

            if full_response.trim().is_empty() {
                if stream_tracker.printed_lines > 0 {
                    print!("\x1B[{}A", stream_tracker.printed_lines);
                    print!("\x1B[J");
                    io::stdout().flush().ok();
                }
            } else if stream_tracker.printed_lines > 0 && is_short_enough {
                // Erase the live-streamed text box to replace it with formatted markdown
                print!("\x1B[{}A", stream_tracker.printed_lines);
                print!("\x1B[J");
                io::stdout().flush().ok();
                print_boxed_response(content_width, &full_response, &elapsed_str);
            } else {
                // Either no lines were printed, or the response was too long and scrolled.
                // In the latter case, we do not erase (to avoid leaving orphaned lines in scrollback).
                // Instead, we just print the bottom border of the streamed box.
                let l_len = elapsed_str.len();
                let dashes = (content_width + 4).saturating_sub(l_len);
                let left_dashes = dashes / 2;
                let right_dashes = dashes - left_dashes;

                let border_color_fn = |s: &str| s.yellow().to_string();
                let header_color_fn = |s: &str| s.yellow().bold().to_string();

                let bottom = format!(
                    "  {}{}{}{}{}",
                    border_color_fn("╰"),
                    border_color_fn(&"─".repeat(left_dashes)),
                    header_color_fn(&elapsed_str),
                    border_color_fn(&"─".repeat(right_dashes)),
                    border_color_fn("╯")
                );
                println!("{}", bottom);
                std::io::stdout().flush().ok();
            }

            telemetry_messages.extend(typed.take_unshown().iter().map(|text| show_sent(text)));

            // Print telemetry footnotes
            for msg in telemetry_messages {
                println!("{}", msg);
            }
            io::stdout().flush().ok();
        });

        editor.refresh_files();
        sandbox.set_mode(app_config.sandbox_mode);

        let turn_started = std::time::Instant::now();
        let succeeded = tokio::select! {
            res = engine.run_turn(&system_prompt, &request, Some(tx)) => {
                printer.await.ok(); // wait for printer task to finish rendering
                match res {
                    Err(ref e) if e.to_string().starts_with("The user denied") => {
                        println!("\n  {}", "Stopped. Nothing further was done.".yellow());
                    }
                    Err(ref e) => println!("\n  {}", format!("✘ {e:#}").red()),
                    Ok(_) => {}
                }
                res.is_ok()
            }
            _ = async {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = steering.stopped() => {}
                }
            } => {
                printer.abort();
                println!("\n{}", "  Stopped by you.".red().bold());
                false
            }
        };
        drop(listener);
        engine.inbox = None;
        let (unread, draft) = steering.leftovers();
        if succeeded {
            waiting.extend(unread);
            editor.draft = draft;
        } else {
            // Do not start something new after the user stopped or an error; let them decide.
            let parts = unread.into_iter().chain([draft]);
            editor.draft = parts
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
        }
        match sandbox.finish_turn(succeeded).await {
            Ok(Some(message)) => println!("  {}", message.dimmed()),
            Ok(None) => {}
            Err(e) => println!("  {}", format!("✘ {e:#}").red()),
        }
        if let Some(checkpoints) = engine.checkpoints.as_mut() {
            match checkpoints.finish() {
                Ok(changed) if !changed.is_empty() => println!(
                    "  {} {}",
                    style("Changed:").dimmed(),
                    format!("{} file(s) (/undo to restore)", changed.len()).dimmed()
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!("Could not record the turn for /undo: {e}"),
            }
        }

        // One line of statistics
        let usage = engine.last_turn.usage;
        let mut facts = Vec::new();
        if usage.input + usage.output > 0 {
            let cached = match usage.cached {
                0 => String::new(),
                n => format!(" ({n} cached)"),
            };
            facts.push(format!(
                "{} tokens in{cached}, {} out",
                usage.input, usage.output
            ));
        }
        facts.push(format!("{}s", turn_started.elapsed().as_secs()));
        println!("  {}", facts.join(" · ").dimmed());

        // Flush metrics to disk after every turn so /evolve can see them immediately
        if let Some(m) = &engine.metrics
            && let Ok(state_dir) = config::get_state_dir()
        {
            let _ = m.flush_to_disk(&state_dir.join("sessions"));
        }

        // Re-resolve active mcp_config.json path so newly created ./mcp_config.json is detected
        let local_mcp = std::path::Path::new("mcp_config.json");
        let resolved_mcp_path = if local_mcp.exists() {
            local_mcp.to_path_buf()
        } else {
            config::get_config_dir()
                .map(|d| d.join("mcp_config.json"))
                .unwrap_or_else(|_| active_mcp_path.clone())
        };
        let path_changed = resolved_mcp_path != active_mcp_path;
        let current_mcp_modified = resolved_mcp_path
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok());

        if path_changed || current_mcp_modified != last_mcp_modified {
            println!("\n🔄 [MCP] Detected changes in mcp_config.json. Scheduling safe reload...");
            match init_mcp_tools().await {
                Ok((new_mcp_registry, mcp_tools)) => {
                    _mcp_registry = new_mcp_registry; // Drops the old registry and kills old processes

                    let mut all_mcp_map = std::collections::HashMap::new();
                    for t in mcp_tools {
                        all_mcp_map.insert(
                            t.name.clone(),
                            std::sync::Arc::new(t) as std::sync::Arc<dyn crate::tools::Tool>,
                        );
                    }

                    // Update state
                    {
                        let mut state = engine.dynamic_registry.lock().unwrap();
                        state.all_mcp_tools = all_mcp_map;
                        // Clean up any active tools that no longer exist
                        let keys: std::collections::HashSet<String> =
                            state.all_mcp_tools.keys().cloned().collect();
                        state.active_tools.retain(|name| keys.contains(name));
                        state.changed = true;
                    }

                    active_mcp_path = resolved_mcp_path;
                    last_mcp_modified = current_mcp_modified;
                    println!("✔ [MCP] Configuration reloaded and tools updated successfully!");
                }
                Err(e) => {
                    eprintln!("⚠️  [MCP] Failed to reload configuration: {}", e);
                }
            }
        }
    }

    #[allow(unreachable_code)]
    Ok(())
}

fn model_registry_build_lookup_client() -> reqwest::Client {
    crate::model::registry::build_lookup_client()
}

fn exit_gracefully(engine: &engine::Engine, start_time: chrono::DateTime<Local>) -> ! {
    let mut total_tool_calls = 0;
    let mut user_turns = 0;
    if let Some(m) = &engine.metrics {
        if let Ok(state_dir) = config::get_state_dir() {
            let sessions_dir = state_dir.join("sessions");
            let _ = m.flush_to_disk(&sessions_dir);
        }
        let summary = m.summary();
        total_tool_calls = summary.total_tool_calls;
        user_turns = summary.turn_count;
    }

    if user_turns == 0 {
        user_turns = engine
            .global_messages
            .iter()
            .filter(|msg| context::user_input(msg).is_some())
            .count();
    }

    let end_time = Local::now();
    let duration = end_time.signed_duration_since(start_time);
    let duration_str = if duration.num_minutes() > 0 {
        format!(
            "{}m {}s",
            duration.num_minutes(),
            duration.num_seconds() % 60
        )
    } else {
        format!("{}s", duration.num_seconds())
    };

    // Restore terminal to cooked mode BEFORE printing so that println! newlines
    // land at column 0 correctly (raw mode requires explicit \r\n otherwise).
    let _ = crossterm::terminal::disable_raw_mode();
    print!("\x1b[?2004l");
    let _ = io::stdout().flush();

    println!();
    println!("{}", style("Resume this session with:").bold().cyan());
    println!("  helix --resume {}", engine.session.id);
    println!();
    println!("Session:        {}", engine.session.id);
    println!("Duration:       {}", duration_str);
    println!(
        "Messages:       {} ({} user, {} tool calls)",
        engine.global_messages.len(),
        user_turns,
        total_tool_calls
    );
    println!();

    if let Some(telemetry) = crate::core::TelemetryManager::global() {
        telemetry.shutdown_sync();
    }

    crate::tools::process::kill_all();
    std::process::exit(0);
}

fn print_boxed_response(content_width: usize, full_response: &str, elapsed_str: &str) {
    let title = "Helix";
    let border_color_fn = |s: &str| s.yellow().to_string();
    let header_color_fn = |s: &str| s.yellow().bold().to_string();
    let dashes_count = content_width.saturating_sub(title.len());
    print!("  ");
    print!("{}", border_color_fn("╭── "));
    print!("{}", header_color_fn(title));
    println!(
        "{}",
        border_color_fn(&format!(" {}╮", "─".repeat(dashes_count)))
    );

    let pipe = "│".yellow().to_string();

    // Render using termimad with default skin
    let skin = termimad::MadSkin::default();
    let fmt_text = termimad::FmtText::from_text(&skin, full_response.into(), Some(content_width));
    let rendered_str = fmt_text.to_string();

    for line in rendered_str.lines() {
        let expanded_line = line.replace('\t', "    ");
        let clean_line = console::strip_ansi_codes(&expanded_line);
        let display_width = clean_line.width();
        let pad = content_width.saturating_sub(display_width);
        println!("  {}  {}{}  {}", pipe, expanded_line, " ".repeat(pad), pipe);
    }

    // Print bottom border
    let l_len = elapsed_str.len();
    let dashes = (content_width + 4).saturating_sub(l_len);
    let left_dashes = dashes / 2;
    let right_dashes = dashes - left_dashes;
    let bottom = format!(
        "  {}{}{}{}{}",
        border_color_fn("╰"),
        border_color_fn(&"─".repeat(left_dashes)),
        header_color_fn(elapsed_str),
        border_color_fn(&"─".repeat(right_dashes)),
        border_color_fn("╯")
    );
    println!("{}", bottom);
    std::io::stdout().flush().ok();
}

struct StreamTracker {
    current_line: String,
    printed_lines: usize,
    started: bool,
    pipe: String,
    leading_whitespace: String,
}

impl StreamTracker {
    fn new(_content_width: usize) -> Self {
        Self {
            current_line: String::new(),
            printed_lines: 0,
            started: false,
            pipe: "│".yellow().to_string(),
            leading_whitespace: String::new(),
        }
    }

    fn start(&mut self) {
        let border_color_fn = |s: &str| s.yellow().to_string();
        let header_color_fn = |s: &str| s.yellow().bold().to_string();

        let content_width = get_content_width();
        let title = "Helix";
        let dashes_count = content_width.saturating_sub(title.len());
        print!("  ");
        print!("{}", border_color_fn("╭── "));
        print!("{}", header_color_fn(title));
        println!(
            "{}",
            border_color_fn(&format!(" {}╮", "─".repeat(dashes_count)))
        );

        self.printed_lines += 1;

        print!("  {}  ", self.pipe);
        std::io::stdout().flush().ok();
        self.started = true;
    }

    fn print_token(&mut self, token: &str) {
        if !self.started {
            if token.chars().all(|c| c.is_whitespace()) {
                self.leading_whitespace.push_str(token);
                return;
            } else {
                self.start();
                if !self.leading_whitespace.is_empty() {
                    let ws = std::mem::take(&mut self.leading_whitespace);
                    self.print_token_inner(&ws);
                }
            }
        }
        self.print_token_inner(token);
    }

    fn print_token_inner(&mut self, token: &str) {
        let content_width = get_content_width();
        let parts: Vec<&str> = token.split('\n').collect();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                self.flush_current_line();
            }

            self.current_line.push_str(part);

            while self.current_line.width() > content_width {
                let mut last_space_idx = None;
                let chars: Vec<char> = self.current_line.chars().collect();
                let mut prefix_width = 0;
                let mut fit_char_count = 0;
                for (idx, &c) in chars.iter().enumerate() {
                    let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                    if prefix_width + w > content_width {
                        break;
                    }
                    prefix_width += w;
                    fit_char_count += 1;
                    if c == ' ' {
                        last_space_idx = Some(idx + 1);
                    }
                }

                let split_idx = if let Some(space_idx) = last_space_idx {
                    space_idx
                } else {
                    fit_char_count
                };

                let fit: String = chars[..split_idx].iter().collect();
                let rem: String = chars[split_idx..].iter().collect();

                let fit_clean = console::strip_ansi_codes(&fit);
                let fit_display_w = fit_clean.width();
                let fit_pad = content_width.saturating_sub(fit_display_w);
                print!("\r\x1B[K");
                println!(
                    "  {}  {}{}  {}",
                    self.pipe,
                    fit,
                    " ".repeat(fit_pad),
                    self.pipe
                );
                self.printed_lines += 1;

                self.current_line = rem;
                print!("  {}  ", self.pipe);
            }
        }

        print!("\r\x1B[K");
        print!("  {}  {}", self.pipe, self.current_line);
        std::io::stdout().flush().ok();
    }

    fn flush_current_line(&mut self) {
        let content_width = get_content_width();
        let clean = console::strip_ansi_codes(&self.current_line);
        let display_w = clean.width();
        let pad = content_width.saturating_sub(display_w);
        print!("\r\x1B[K");
        println!(
            "  {}  {}{}  {}",
            self.pipe,
            self.current_line,
            " ".repeat(pad),
            self.pipe
        );
        self.printed_lines += 1;
        self.current_line.clear();
        print!("  {}  ", self.pipe);
        std::io::stdout().flush().ok();
    }

    fn finish(&mut self) {
        if !self.started {
            return;
        }
        let content_width = get_content_width();
        let clean = console::strip_ansi_codes(&self.current_line);
        let display_w = clean.width();
        let pad = content_width.saturating_sub(display_w);
        print!("\r\x1B[K");
        println!(
            "  {}  {}{}  {}",
            self.pipe,
            self.current_line,
            " ".repeat(pad),
            self.pipe
        );
        self.printed_lines += 1;
        self.current_line.clear();
        std::io::stdout().flush().ok();
    }
}

/// Show a resumed conversation: what was said, without tool traffic.
fn print_history(messages: &[serde_json::Value]) {
    for msg in messages {
        let shown = match msg["role"].as_str() {
            Some("user") => context::user_input(msg).map(|text| ("user", text)),
            Some("assistant") => msg["content"].as_str().map(|text| ("assistant", text)),
            _ => None,
        };
        if let Some((role, text)) = shown
            && !text.trim().is_empty()
        {
            print_message(role, text);
            println!();
        }
    }
}

fn undo_last_turn(engine: &mut engine::Engine) {
    let Some(checkpoints) = engine.checkpoints.as_mut() else {
        println!("{}", style("✘ /undo needs a git repository.").red());
        return;
    };
    match checkpoints.undo() {
        Ok(None) => println!("{}", style("Nothing to undo in this session.").yellow()),
        Ok(Some(report)) => {
            println!(
                "{}",
                style(format!(
                    "✔ Restored {} file(s) changed by: {}",
                    report.restored.len(),
                    report.label
                ))
                .green()
            );
            for path in &report.restored {
                println!("    {path}");
            }
            for path in &report.skipped {
                println!(
                    "    {}",
                    style(format!("{path} (left alone: it changed again since)")).yellow()
                );
            }
            // Otherwise the model would go on believing its edits are in place.
            engine.global_messages.push(serde_json::json!({
                "role": "user",
                "_note": true,
                "content": format!(
                    "[Note] The user undid your last changes to: {}. Read these files again before editing them.",
                    report.restored.join(", ")
                ),
            }));
        }
        Err(e) => println!("{}", style(format!("✘ Undo failed: {e:#}")).red()),
    }
}

fn print_permissions() {
    let rules = policy::config_rules();
    let grants = policy::session_grants();
    println!("\n  {}", style("PERMISSIONS").bold().cyan());
    println!("  {}", style("─".repeat(50)).color256(240));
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
    println!(
        "\n  Everything else that changes something asks first{}.\n",
        if crate::cli::helpers::is_autonomous() {
            ", but autonomous mode is ON, so nothing asks"
        } else {
            ""
        }
    );
}

const SESSION_SUMMARY_PROMPT: &str = "You are a professional software engineer summarizing a pair programming session. \
    Generate a high-signal markdown document summarizing this coding session. \
    Be extremely concise and professional, strictly limiting the summary to under 300 words. \
    Avoid any introductory or closing chatter. Report only what the transcript shows. \
    Use the following format:\n\
    # Session Summary: [Brief Title]\n\
    - **Core Goal**: [One sentence describing the objective]\n\
    - **Successful Implementations**: [Bullet list of verified changes, tools, or commands that worked successfully]\n\
    - **Errors & Blockers Resolved**: [Bullet list of issues encountered and how they were solved]\n\
    - **Key Context Patterns**: [Bullet list of architectural or path conventions discovered]";

/// Summarize a session, save the summary and index it for the current workspace. Returns where
/// it was saved, or `None` if there was nothing to summarize.
async fn save_session_summary(
    model: &dyn crate::model::ModelAdapter,
    memory_engine: Option<&mut memory::HelixMemoryEngine>,
    messages: &[serde_json::Value],
    session_id: &str,
) -> Result<Option<std::path::PathBuf>> {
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
    if let Some(memory_engine) = memory_engine {
        // Scoped to this workspace: details of one project must not surface in another.
        let workspace = std::env::current_dir()?;
        memory_engine.insert(&summary, None, &workspace.to_string_lossy())?;
    }
    Ok(Some(path))
}

async fn generate_and_save_reflection(engine: &mut engine::Engine) {
    if engine.global_messages.is_empty() {
        return;
    }
    println!("\n🧠 [Memory] Generating session reflection summary...");
    let saved = save_session_summary(
        engine.model.as_ref(),
        engine.memory.as_mut(),
        &engine.global_messages,
        &engine.session.id,
    )
    .await;
    match saved {
        Ok(Some(path)) => println!("✔ [Memory] Session summary saved to {}", path.display()),
        Ok(None) => {}
        Err(e) => eprintln!("⚠️  [Memory] Could not save a session summary: {e:#}"),
    }
}
