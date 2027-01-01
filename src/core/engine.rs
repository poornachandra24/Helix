#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::too_many_arguments,
    clippy::for_kv_map
)]

use crate::core::progress::{Progress, ProgressSender};
use anyhow::{Context, Result};
use console::style;
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::Instrument;

use super::checkpoint::Checkpoints;
use super::context::{ContextManager, TokenEstimator};
use super::metrics::{MetricsCollector, TurnTimer};
use super::persistence::Session;
use super::verify::{self, CheckKind, Verifier};
use crate::model::{ModelAdapter, ModelResponse, TokenUsage, ToolCall};
use crate::tools::scope::{TurnScope, describe_call};
use crate::tools::{ToolOutcome, ToolRegistry, ToolStatus};

/// Largest tool result put into the conversation. Tools shorten their own output; this bounds
/// the ones that do not.
const MAX_RESULT_CHARS: usize = 16_000;
/// How often an answer cut off by the output limit is continued.
const MAX_CONTINUATIONS: usize = 3;
/// How often failing tests are handed back to the model at the end of a turn.
const MAX_TEST_ROUNDS: usize = 3;

/// Returns text that arrived for the agent since it was last asked.
pub type Inbox = Box<dyn FnMut() -> Option<String> + Send>;

const SUMMARY_PROMPT: &str = "You compress the history of a coding session so that the agent can continue without it. \
    From the transcript, write a short plain-text summary covering: what the user asked for and any constraints they gave; \
    files read or changed and the relevant facts found in them; commands run and their outcome; decisions made; \
    and what remains to be done. Keep exact paths, names and error messages. Do not invent anything and do not address the user.";

const REFLECTION_PROMPT: &str = "You review a coding agent's progress after a tool call failed. Compare where the work stands with \
    where it has to end up. Reply with exactly these three lines, each at most two sentences, with no preamble:\n\
    Current state: what is done, and why the call failed\n\
    Target state: what must be true for the user's request to be fulfilled\n\
    Gap: what to do next, differently from before, to get from one to the other\n\
    Refer to exact paths, arguments and errors.";

/// Whether the code changed in a turn was checked afterwards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Verification {
    /// Code files were changed.
    pub edited: bool,
    /// A command ran after the last change.
    pub ran_command: bool,
    /// Result of the last test, build or lint command after the last change.
    pub last_check: Option<bool>,
    /// That check ran tests, rather than only compiling.
    pub tested: bool,
}

impl Verification {
    pub fn label(&self) -> &'static str {
        match (self.edited, self.last_check) {
            (false, _) => "not_needed",
            (true, None) => "unverified",
            (true, Some(true)) => "passed",
            (true, Some(false)) => "failed",
        }
    }

    fn changed(&mut self, path: &str) {
        if !is_prose(path) {
            *self = Self {
                edited: true,
                ..Default::default()
            };
        }
    }

    fn checked(&mut self, passed: bool, kind: CheckKind) {
        self.last_check = Some(passed);
        self.tested = kind == CheckKind::Test;
    }

    fn observe(&mut self, call: &ToolCall, outcome: &ToolOutcome) {
        if outcome.status != ToolStatus::Ok {
            return;
        }
        match call.name.as_str() {
            "write_file" | "str_replace" => {
                self.changed(call.args["path"].as_str().unwrap_or(""));
            }
            "bash" => {
                self.ran_command = true;
                if let Some(kind) = verify::classify(call.args["cmd"].as_str().unwrap_or("")) {
                    self.checked(outcome.text.starts_with("exit_code=0\n"), kind);
                }
            }
            _ => {}
        }
    }
}

fn is_prose(path: &str) -> bool {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    matches!(ext, "md" | "txt" | "rst" | "adoc")
}

/// One line about a finished tool call.
fn activity_line(call: &ToolCall, outcome: &ToolOutcome, seconds: u64) -> String {
    let what = describe_call(&call.name, &call.args);
    let first = outcome.text.lines().next().unwrap_or("");
    let exit = first.strip_prefix("exit_code=").unwrap_or("0");
    let (mark, mut notes) = match outcome.status {
        ToolStatus::Ok if call.name == "bash" && exit != "0" => {
            (style("✘").red(), vec![format!("exit {exit}")])
        }
        ToolStatus::Ok => (style("●").color256(150), vec![]),
        ToolStatus::Denied | ToolStatus::Redirected => {
            (style("✘").yellow(), vec!["declined".to_string()])
        }
        ToolStatus::Blocked => (
            style("✘").yellow(),
            vec!["blocked by your rules".to_string()],
        ),
        ToolStatus::Timeout => (style("✘").red(), vec!["timed out".to_string()]),
        ToolStatus::Error => {
            let prefix = format!("Error in tool '{}': ", call.name);
            let error = first.strip_prefix(&prefix).unwrap_or(first);
            (
                style("✘").red(),
                vec![crate::tools::output::preview(error, 90)],
            )
        }
    };
    if seconds >= 2 {
        notes.push(format!("{seconds}s"));
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" · {}", notes.join(" · "))
    };
    format!(
        "  {mark} {}{}",
        style(what).color256(250),
        style(notes).color256(243)
    )
}

/// What happened during a turn.
#[derive(Debug, Clone, Default)]
pub struct TurnReport {
    pub steps: usize,
    pub tool_calls: usize,
    pub healer_retries: usize,
    pub compacted: bool,
    pub tools: Vec<String>,
    /// Files changed by file tools and subagents, in order of first change.
    pub changed: Vec<String>,
    pub usage: TokenUsage,
    pub verification: Verification,
}

impl TurnReport {
    fn note_change(&mut self, path: &str) {
        if !self.changed.iter().any(|p| p == path) {
            self.changed.push(path.to_string());
        }
        self.verification.changed(path);
    }
}

/// A message written by Helix rather than typed by the user.
fn note(text: impl Into<String>) -> Value {
    json!({ "role": "user", "content": text.into(), "_note": true })
}

/// Execute one call inside its own trace span.
async fn run_tool(
    registry: Arc<ToolRegistry>,
    call: ToolCall,
    scope: Arc<TurnScope>,
) -> ToolOutcome {
    let started = std::time::Instant::now();
    let shown = call.clone();
    let span = tracing::info_span!(
        "tool_call",
        tool.name = %call.name,
        tool.id = %call.id,
        tool.args = %call.args,
        tool.success = tracing::field::Empty,
        tool.output = tracing::field::Empty,
        tool.error = tracing::field::Empty,
        dataset.is_training_signal = true,
    );
    let outcome = scope
        .clone()
        .run(registry.dispatch(&call.name, call.args))
        .instrument(span.clone())
        .await;
    scope.line(&activity_line(
        &shown,
        &outcome,
        started.elapsed().as_secs(),
    ));
    let is_ok = outcome.status == ToolStatus::Ok;
    span.record("tool.success", is_ok);
    if !is_ok {
        span.record("tool.error", outcome.text.as_str());
    }
    let preview = crate::tools::output::preview(&outcome.text, 2048);
    span.record("tool.output", preview.as_str());
    outcome
}

#[cfg(test)]
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;
    for (val_a, val_b) in a.iter().zip(b.iter()) {
        dot += val_a * val_b;
        norm_a += val_a * val_a;
        norm_b += val_b * val_b;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// Pre-configured list of static conversational greetings and common starter questions
/// mapped to direct, instant response text to avoid model invocation overhead.
pub const GREETINGS: &[(&str, &str)] = &[
    ("hi", "Hello! How can I help you today?"),
    ("hello", "Hello! How can I help you today?"),
    ("hey", "Hey there! How can I help you today?"),
    (
        "sup",
        "Not much! How can I help you with your codebase today?",
    ),
    ("yo", "Yo! How can I help you today?"),
    (
        "hello there",
        "General Kenobi! Or rather, hello! How can I help you today?",
    ),
    ("hi there", "Hello! How can I help you today?"),
    (
        "how are you",
        "I'm doing great, thank you! Ready to help you with your code.",
    ),
    (
        "what are you",
        "This is Helix, a general-purpose AI harness that runs on your machine. The language model you configured does the thinking; Helix gives it tools, permissions, sandboxes and checks.",
    ),
    (
        "who are you",
        "This is Helix, a general-purpose AI harness that runs on your machine, using the language model you configured.",
    ),
    (
        "what is this",
        "This is Helix, a general-purpose AI harness that runs on your machine and works with local or cloud models.",
    ),
    (
        "how does this work",
        "Helix connects to your LLM provider of choice, manages workspace memories, and executes tools like bash and file operations to help you build software.",
    ),
    (
        "what can you do",
        "I can search and read workspace files, execute sandboxed shell commands, run local tools via the Model Context Protocol (MCP), and help you write or debug code.",
    ),
];

/// Parse a structured image attachment marker emitted by `read_file` / `read_image`.
/// Returns `(path, mime_type, byte_len, data_url)` if valid.
pub fn parse_image_attachment(result: &str) -> Option<(String, String, usize, String)> {
    let json_str = result.strip_prefix(crate::tools::builtins::IMAGE_ATTACHMENT_PREFIX)?;
    let val: Value = serde_json::from_str(json_str).ok()?;
    let path = val.get("path")?.as_str()?.to_string();
    let mime = val.get("mime_type")?.as_str()?.to_string();
    let bytes = val.get("bytes")?.as_u64()? as usize;
    let data_url = val.get("data_url")?.as_str()?.to_string();
    Some((path, mime, bytes, data_url))
}

/// Build an OpenAI-compatible multimodal `content` array from a text prompt and image paths/URLs.
pub fn build_user_content_with_images(input: &str, images: &[String]) -> Result<Value> {
    let mut parts = vec![json!({
        "type": "text",
        "text": input
    })];
    for img in images {
        let data_url = if img.starts_with("data:image/")
            || img.starts_with("http://")
            || img.starts_with("https://")
        {
            img.clone()
        } else {
            let mime = crate::tools::builtins::detect_image_mime(img).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unsupported image format '{}'. Supported: .png, .jpg, .jpeg, .gif, .webp",
                    img
                )
            })?;
            let bytes = std::fs::read(img)
                .map_err(|e| anyhow::anyhow!("Cannot read image '{}': {}", img, e))?;
            if bytes.is_empty() {
                anyhow::bail!("Image file '{}' is empty", img);
            }
            crate::tools::builtins::encode_image_data_url(&bytes, mime)
        };
        parts.push(json!({
            "type": "image_url",
            "image_url": { "url": data_url }
        }));
    }
    Ok(Value::Array(parts))
}

/// The engine loop: coordinates model calls, tool dispatch,
/// local healer retries, metrics recording, and semantic query projection adaptation.
pub struct Engine {
    /// Boxed model adapter — swap providers at runtime without recompiling.
    pub model: Box<dyn ModelAdapter>,
    pub context: ContextManager,
    /// Wrapped in Arc so individual tools can be cloned into parallel tasks.
    pub tools: Arc<ToolRegistry>,
    pub session: Session,
    pub global_messages: Vec<Value>,
    max_iterations: usize,
    max_retries: usize,
    /// Metrics collector. None in headless/benchmark mode to avoid disk writes.
    pub metrics: Option<MetricsCollector>,
    /// Local quantized semantic memory store.
    pub memory: Option<crate::memory::HelixMemoryEngine>,
    pub core_tools: std::collections::HashMap<String, Arc<dyn crate::tools::Tool>>,
    pub dynamic_registry: crate::tools::SharedRegistryState,
    pub enable_reflection: bool,
    pub is_headless: bool,
    /// Statistics of the current or most recent turn.
    pub last_turn: TurnReport,
    /// Snapshots for `/undo`. `None` where unsupported or unwanted.
    pub checkpoints: Option<Checkpoints>,
    /// Checks edits and runs the project's tests.
    pub verifier: Option<Verifier>,
    /// Run the project's tests at the end of a turn that changed code. A configured test command
    /// also runs without this.
    pub run_tests: bool,
    /// Name of the subagent this engine runs.
    pub agent: Option<String>,
    /// The turn that started this subagent; it is told about tokens used.
    pub parent: Option<Arc<TurnScope>>,
    pub inbox: Option<Inbox>,
    /// Scope of the current or most recent turn.
    scope: Arc<TurnScope>,
    /// Tokens used by subagents in earlier turns.
    delegated: TokenUsage,
    /// Tokens already reported to `parent`.
    reported: TokenUsage,
}

impl Engine {
    pub fn new(
        model: Box<dyn ModelAdapter>,
        context: ContextManager,
        tools: ToolRegistry,
        session: Session,
        core_tools: std::collections::HashMap<String, Arc<dyn crate::tools::Tool>>,
        dynamic_registry: crate::tools::SharedRegistryState,
    ) -> Self {
        model.set_context_window(context.budget.model_window);
        Self {
            model,
            context,
            tools: Arc::new(tools),
            session,
            global_messages: vec![],
            max_iterations: 20,
            max_retries: 3,
            metrics: None,
            memory: None,
            core_tools,
            dynamic_registry,
            enable_reflection: true,
            is_headless: false,
            last_turn: TurnReport::default(),
            checkpoints: None,
            verifier: None,
            run_tests: false,
            agent: None,
            parent: None,
            inbox: None,
            scope: Arc::default(),
            delegated: TokenUsage::default(),
            reported: TokenUsage::default(),
        }
    }

    /// Tokens used so far, including by subagents.
    pub fn usage(&self) -> TokenUsage {
        let mut total = self.model.usage();
        total.add(self.delegated);
        total.add(self.scope.delegated().usage);
        total
    }

    fn report_usage(&mut self) {
        let total = self.usage();
        if let Some(parent) = &self.parent {
            let new = total.since(self.reported);
            parent.delegate(|d| d.usage.add(new));
        }
        self.reported = total;
    }

    pub fn with_reflection(mut self, enabled: bool) -> Self {
        self.enable_reflection = enabled;
        self
    }

    pub fn with_headless(mut self, headless: bool) -> Self {
        self.is_headless = headless;
        self
    }

    pub fn with_max_iterations(mut self, iters: usize) -> Self {
        self.max_iterations = if iters == 0 { usize::MAX } else { iters };
        self
    }

    /// Dynamically updates the engine's active tool registry at runtime.
    /// Re-evaluates token counts for the new tool descriptors and adjusts the active context budget accordingly.
    pub fn update_tools(&mut self, tools: ToolRegistry) {
        let descs = tools.descriptors();
        self.tools = Arc::new(tools);
        self.context.budget.tool_descriptor_tokens =
            crate::core::context::TokenEstimator::estimate_tool_descriptors(&descs);
    }

    /// Bind a semantic memory engine to this execution context.
    pub fn with_memory(mut self, memory: crate::memory::HelixMemoryEngine) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Bind a metrics collector to log session stats to disk.
    pub fn with_metrics(mut self, collector: MetricsCollector) -> Self {
        self.metrics = Some(collector);
        self
    }

    pub fn update_model(&mut self, new_model: Box<dyn ModelAdapter>, new_context: ContextManager) {
        new_model.set_context_window(new_context.budget.model_window);
        self.model = new_model;
        self.context = new_context;
    }

    // ──────────────────────────────────────────────
    // Internal helpers
    // ──────────────────────────────────────────────

    /// Explain a malformed tool call to the model.
    fn classify_and_diagnose_parse_error(&self, error: &str, raw_text: &str) -> String {
        let mut tool_name = None;
        if let Ok(parsed) = serde_json::from_str::<Value>(raw_text) {
            if let Some(name) = parsed.get("name").and_then(|n| n.as_str()) {
                tool_name = Some(name.to_string());
            } else if let Some(first) = parsed.as_array().and_then(|c| c.first()) {
                tool_name = first
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.to_string());
            }
        } else if let Some(start_idx) = raw_text.find("\"name\"") {
            let sub = &raw_text[start_idx..];
            if let Some(colon_idx) = sub.find(':') {
                let val_sub = &sub[colon_idx + 1..];
                if let Some(q1) = val_sub.find('"') {
                    let after_q1 = &val_sub[q1 + 1..];
                    if let Some(q2) = after_q1.find('"') {
                        tool_name = Some(after_q1[..q2].to_string());
                    }
                }
            }
        }

        let mut diagnosis = format!(
            "Your tool call failed to parse.\nError details: {}\n",
            error
        );

        if let Some(ref name) = tool_name {
            if self.tools.get(name).is_none() {
                let valid_names: Vec<String> = self
                    .tools
                    .descriptors()
                    .iter()
                    .map(|d| d.name.clone())
                    .collect();
                diagnosis.push_str(&format!(
                    "Tool name '{}' is NOT registered. Available tools are: {:?}.\nChoose only from the registered tools.\n",
                    name, valid_names
                ));
            } else {
                let tool = self.tools.get(name).unwrap();
                let schema = tool.parameters_schema();
                diagnosis.push_str(&format!(
                    "For tool '{}', the expected JSON parameter schema is:\n{}\n",
                    name,
                    serde_json::to_string_pretty(&schema).unwrap_or_default()
                ));

                if let Ok(parsed) = serde_json::from_str::<Value>(raw_text) {
                    let args = parsed
                        .get("arguments")
                        .or_else(|| parsed.get("args"))
                        .unwrap_or(&parsed);
                    if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
                        let mut missing = Vec::new();
                        for req_field in required {
                            if let Some(field_name) =
                                req_field.as_str().filter(|name| args.get(*name).is_none())
                            {
                                missing.push(field_name);
                            }
                        }
                        if !missing.is_empty() {
                            diagnosis.push_str(&format!(
                                "Critical: Missing required fields: {:?}. You MUST provide these fields.\n",
                                missing
                            ));
                        }
                    }
                }
            }
        } else {
            diagnosis.push_str("Suggestions:\n- Make sure all quotes and commas are properly closed.\n- Follow the markdown ```json ... ``` format precisely.\n- Do not include conversational text or preamble inside the JSON block if calling a tool.\n");
        }

        diagnosis
    }

    /// Attempt to get a valid (non-parse-error) response, retrying via the
    /// Local Healer on malformed tool JSON.
    ///
    /// Returns `(response, retries_used)` so the caller can record healer activity.
    async fn get_valid_action(
        &mut self,
        system_prompt: &str,
        extra_messages: &[Value],
        stream_tx: Option<ProgressSender>,
    ) -> Result<(ModelResponse, usize)> {
        let tools = self.tools.descriptors();
        let mut local_messages = self.global_messages.clone();
        local_messages.extend_from_slice(extra_messages);
        let mut retries_used = 0usize;

        for attempt in 1..=self.max_retries {
            let tx = if attempt == 1 {
                stream_tx.clone()
            } else {
                None
            };

            if attempt > 1 {
                retries_used += 1;
                tracing::warn!(attempt, max = self.max_retries, "Local Healer retry");
            }

            let response = self
                .model
                .call(system_prompt, &local_messages, tools.clone(), tx)
                .await?;

            match response {
                ModelResponse::ToolCalls(..)
                | ModelResponse::EndTurn(_)
                | ModelResponse::Truncated(_) => {
                    return Ok((response, retries_used));
                }
                ModelResponse::ParseError { raw_text, error } => {
                    if let Some(ref tx_val) = stream_tx {
                        let _ = tx_val.send(Progress::Restart);
                    }
                    self.scope.line(&format!(
                        "  {}",
                        style("▲ The tool call was malformed; asking again").yellow()
                    ));
                    tracing::warn!(%error, "Tool JSON parse error, healing");

                    let diagnosis = self.classify_and_diagnose_parse_error(&error, &raw_text);

                    local_messages.push(json!({"role": "assistant", "content": raw_text}));
                    local_messages.push(json!({
                        "role": "user",
                        "content": diagnosis
                    }));
                }
            }
        }

        anyhow::bail!("Local Healer exhausted {} retries", self.max_retries)
    }

    /// Run the tool calls of one step.
    ///
    /// Read-only tools run concurrently first; tools that need approval then run one at a time
    /// in their original order. If one is denied, the remaining ones are skipped. Every call gets
    /// an outcome, in the order of `calls`.
    ///
    /// Dropping the returned future (Ctrl-C) stops all running tools.
    async fn dispatch_tools(
        &mut self,
        calls: Vec<ToolCall>,
        stream_tx: Option<ProgressSender>,
    ) -> Vec<(ToolCall, ToolOutcome)> {
        let mut outcomes: Vec<Option<ToolOutcome>> = vec![None; calls.len()];
        let needs_approval = |call: &ToolCall| {
            self.tools
                .get(&call.name)
                .is_some_and(|t| t.requires_confirmation())
        };
        let (serial, parallel): (Vec<usize>, Vec<usize>) =
            (0..calls.len()).partition(|&i| needs_approval(&calls[i]));

        if !parallel.is_empty() {
            if let Some(ref tx) = stream_tx {
                let _ = tx.send(Progress::Busy);
                let status = if parallel.len() == 1 {
                    let call = &calls[parallel[0]];
                    Progress::Status(describe_call(&call.name, &call.args))
                } else {
                    Progress::Status(format!("Running {} lookups", parallel.len()))
                };
                let _ = tx.send(status);
            }
            let mut running = tokio::task::JoinSet::new();
            for i in parallel {
                let registry = Arc::clone(&self.tools);
                let call = calls[i].clone();
                let scope = Arc::clone(&self.scope);
                running.spawn(async move { (i, run_tool(registry, call, scope).await) });
            }
            while let Some(finished) = running.join_next().await {
                match finished {
                    Ok((i, outcome)) => outcomes[i] = Some(outcome),
                    Err(e) => tracing::error!("Tool task failed: {e}"),
                }
            }
        }

        let mut declined = None;
        for i in serial {
            if let Some(status) = declined {
                outcomes[i] = Some(ToolOutcome {
                    status,
                    text: "Skipped: an earlier call in this step was declined.".to_string(),
                });
                continue;
            }
            if let Some(ref tx) = stream_tx {
                let _ = tx.send(Progress::Busy);
                let call = &calls[i];
                let _ = tx.send(Progress::Status(describe_call(&call.name, &call.args)));
            }
            let mut running = tokio::task::JoinSet::new();
            running.spawn(run_tool(
                Arc::clone(&self.tools),
                calls[i].clone(),
                Arc::clone(&self.scope),
            ));
            match running.join_next().await {
                Some(Ok(outcome)) => {
                    if matches!(outcome.status, ToolStatus::Denied | ToolStatus::Redirected) {
                        declined = Some(outcome.status);
                    }
                    outcomes[i] = Some(outcome);
                }
                Some(Err(e)) => tracing::error!("Tool task failed: {e}"),
                None => {}
            }
        }

        calls
            .into_iter()
            .zip(outcomes)
            .map(|(call, outcome)| {
                let outcome = outcome.unwrap_or_else(|| ToolOutcome {
                    status: ToolStatus::Error,
                    text: format!("Error in tool '{}': it crashed", call.name),
                });
                (call, outcome)
            })
            .collect()
    }

    /// Apply tools that were loaded or unloaded since the last step.
    fn refresh_tools(&mut self) {
        let mut rebuilt = ToolRegistry::new();
        {
            let Ok(mut state) = self.dynamic_registry.lock() else {
                return;
            };
            if !state.changed {
                return;
            }
            state.changed = false;
            for tool in self.core_tools.values() {
                rebuilt.register_arc(tool.clone());
            }
            for name in &state.active_tools {
                if self.core_tools.contains_key(name) {
                    tracing::warn!(tool = %name, "MCP tool ignored: it has the name of a built-in tool");
                } else if let Some(tool) = state.all_mcp_tools.get(name) {
                    rebuilt.register_arc(tool.clone());
                }
            }
        }
        self.update_tools(rebuilt);
    }

    /// Loaded skills, as a message sent with each call but not kept in the history.
    fn skills_message(&self) -> Option<Value> {
        let state = self.dynamic_registry.lock().ok()?;
        let mut names: Vec<&String> = state.active_skills.iter().collect();
        names.sort();
        let sections: Vec<String> = names
            .into_iter()
            .filter_map(|name| {
                let content = state.all_skills.get(name)?;
                Some(format!("--- Skill: {name} ---\n{}", content.trim()))
            })
            .collect();
        if sections.is_empty() {
            return None;
        }
        Some(note(format!(
            "<helix-context>\nSkills you have loaded:\n{}\n</helix-context>",
            sections.join("\n\n")
        )))
    }

    /// Keep the history within the context window, replacing dropped messages with a summary.
    async fn compact_history(&mut self, extra_tokens: usize, stream_tx: &Option<ProgressSender>) {
        let compaction = self
            .context
            .compact(std::mem::take(&mut self.global_messages), extra_tokens);
        // From here on the history is valid even if this future is dropped: the note already
        // contains a mechanical digest of what was omitted.
        self.global_messages = compaction.messages;
        self.last_turn.compacted |= compaction.changed;
        if compaction.omitted.is_empty() {
            return;
        }
        if let Some(tx) = stream_tx {
            let _ = tx.send(Progress::Note(
                "  Compact: summarizing older messages".to_string(),
            ));
        }

        let max_tokens = self.context.summary_tokens();
        let input_chars = self.context.budget.available_for_messages() * 2;
        let request = json!({
            "role": "user",
            "content": format!(
                "Summarize in at most {} words.\n\n<transcript>\n{}\n</transcript>",
                max_tokens / 2,
                super::context::transcript(&compaction.omitted, 1_500, input_chars)
            ),
        });
        let summary = match self
            .model
            .call(SUMMARY_PROMPT, &[request], vec![], None)
            .await
        {
            Ok(ModelResponse::EndTurn(text) | ModelResponse::Truncated(text)) => text,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("Could not summarize omitted messages: {e}");
                return;
            }
        };
        if summary.trim().is_empty() {
            return;
        }
        let summary = crate::tools::output::preview(summary.trim(), max_tokens * 4);
        let current = &mut self.global_messages[ContextManager::NOTE_INDEX];
        let count = current["_omitted"].as_u64().unwrap_or(0) as usize;
        *current = ContextManager::omission_note(count, current["_request"].as_str(), &summary);
    }

    /// After a failure, have the model write down the current state, the target state and how to get
    /// from one to the other, and add that to the history.
    async fn reflect(
        &mut self,
        goal: &str,
        failures: &[(String, String)],
        stream_tx: &Option<ProgressSender>,
    ) {
        if let Some(tx) = stream_tx {
            let _ = tx.send(Progress::Note(format!(
                "    [Self-Correction] '{}' failed. Reflecting...",
                style(&failures[0].0).cyan()
            )));
        }
        let failed: Vec<String> = failures
            .iter()
            .map(|(tool, error)| format!("{tool}: {}", crate::tools::output::preview(error, 1_500)))
            .collect();
        let recent = &self.global_messages[self.global_messages.len().saturating_sub(12)..];
        let request = json!({
            "role": "user",
            "content": format!(
                "<request>\n{}\n</request>\n\n<transcript>\n{}\n</transcript>\n\nFailed calls:\n{}",
                crate::tools::output::preview(goal, 2_000),
                super::context::transcript(recent, 600, 6_000),
                failed.join("\n\n")
            ),
        });
        let advice = match self
            .model
            .call(REFLECTION_PROMPT, &[request], vec![], None)
            .await
        {
            Ok(ModelResponse::EndTurn(text)) if !text.trim().is_empty() => text,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("Reflection failed: {e}");
                return;
            }
        };
        let advice = crate::tools::output::preview(advice.trim(), 1_200);
        if let Some(tx) = stream_tx {
            for line in advice.lines() {
                let _ = tx.send(Progress::Note(format!(
                    "    {} {}",
                    style("│").magenta().dim(),
                    style(line).color256(246)
                )));
            }
        }
        self.global_messages
            .push(note(format!("[Note on the failed calls]\n{advice}")));
    }

    // ──────────────────────────────────────────────
    // Public API
    // ──────────────────────────────────────────────

    /// Run one user turn through the full agent loop.
    ///
    /// `stream_tx`: if `Some`, text tokens for the final answer are sent through
    /// this channel as they arrive so the REPL can print them progressively.
    pub async fn run_turn(
        &mut self,
        system_prompt: &str,
        input: &str,
        stream_tx: Option<ProgressSender>,
    ) -> Result<String> {
        self.run_turn_with_images(system_prompt, input, &[], stream_tx)
            .await
    }

    #[tracing::instrument(
        skip(self, system_prompt, images, stream_tx),
        fields(
            session_id = %self.session.id,
            gen_ai.conversation.id = %self.session.id,
            turn = tracing::field::Empty,
            model = %self.model.model_name(),
            provider = %self.model.provider_name(),
            output = tracing::field::Empty,
            output_len = tracing::field::Empty,
            tool_calls_count = tracing::field::Empty,
            steps_count = tracing::field::Empty,
            turn_quality = tracing::field::Empty,
            dataset.is_training_signal = true,
            dataset.quality_tier = tracing::field::Empty,
            dataset.tools_used = tracing::field::Empty,
            dataset.has_healer_retries = tracing::field::Empty,
            dataset.healer_retry_count = tracing::field::Empty,
            dataset.is_successful = tracing::field::Empty,
            dataset.verification = tracing::field::Empty,
        )
    )]
    pub async fn run_turn_with_images(
        &mut self,
        system_prompt: &str,
        input: &str,
        images: &[String],
        stream_tx: Option<ProgressSender>,
    ) -> Result<String> {
        let turn_index = self.metrics.as_ref().map(|m| m.turn_count()).unwrap_or(0);
        tracing::Span::current().record("turn", turn_index);
        let timer = TurnTimer::start(input);

        self.last_turn = TurnReport::default();
        self.delegated.add(self.scope.delegated().usage);
        self.scope = TurnScope::new(stream_tx.clone(), self.agent.clone());
        let usage_before = self.usage();
        // A cancelled turn can leave calls without results.
        super::context::close_dangling_calls(&mut self.global_messages);

        // ── Check Greetings Cache (Lexical check) ─────────────────────────────
        let cleaned = input.trim().to_lowercase();
        let cleaned_trimmed = cleaned.strip_suffix('?').unwrap_or(&cleaned).trim();
        let mut cache_hit: Option<String> = None;

        // Never intercept greetings in headless/benchmark mode, with images, or on longer prompts
        if !self.is_headless
            && images.is_empty()
            && input.split_whitespace().count() <= 3
            && input.len() <= 30
        {
            for (q, r) in GREETINGS {
                if cleaned == *q || cleaned_trimmed == *q {
                    cache_hit = Some((*r).to_string());
                    break;
                }
            }
        }

        if let Some(response) = cache_hit {
            let span = tracing::Span::current();
            span.record("output", response.as_str());
            span.record("output_len", response.len());
            span.record("tool_calls_count", 0usize);
            span.record("steps_count", 0usize);
            span.record("dataset.quality_tier", "high");
            span.record("dataset.tools_used", "");
            span.record("dataset.has_healer_retries", false);
            span.record("dataset.healer_retry_count", 0usize);
            span.record("dataset.is_successful", true);

            // Echo inputs to local session/global logs
            self.global_messages
                .push(json!({"role": "user", "content": input}));
            self.session
                .append(json!({"event": "user_input", "content": input}))?;

            // Stream response to the user with a dynamic token pacing animation
            if let Some(ref tx) = stream_tx {
                // Clear the querying spinner
                let _ = tx.send(Progress::Idle);
                for token in response.split_inclusive(char::is_whitespace) {
                    let _ = tx.send(Progress::Text(token.to_string()));
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                let _ = tx.send(Progress::Idle);
            }

            self.global_messages
                .push(json!({"role": "assistant", "content": response}));
            self.session
                .append(json!({"event": "assistant_output", "content": response}))?;
            self.scope.close();

            // Record metrics
            if let Some(ref mut collector) = self.metrics {
                let m = timer.finish(
                    turn_index, 0,     // steps
                    0,     // tool calls
                    0,     // healer retries
                    false, // compaction fired
                    false, // is_err
                );
                collector.record(m);
            }

            return Ok(response);
        }

        self.session.append(
            json!({"event": "user_input", "content": input, "images_count": images.len()}),
        )?;

        // Everything that varies per turn goes into the message, not the system prompt, so that
        // providers can reuse their prompt cache.
        let context_block = self.turn_context(input, &stream_tx);
        let prompt = format!("{input}\n\n<helix-context>\n{context_block}</helix-context>");
        let user_content = if images.is_empty() {
            json!(prompt)
        } else {
            build_user_content_with_images(&prompt, images)?
        };
        self.global_messages
            .push(json!({"role": "user", "content": user_content, "_input": input}));

        let stream_tx_clone = stream_tx.clone();
        let result = self.run_turn_inner(system_prompt, input, stream_tx).await;
        self.scope.close();
        self.last_turn.usage = self.usage().since(usage_before);
        self.report_usage();
        let turn = self.last_turn.clone();

        if let Some(ref tx) = stream_tx_clone {
            let warning = match (turn.verification.label(), turn.verification.ran_command) {
                ("unverified", false) => "  ▲ Code was changed but not tested",
                ("unverified", true) => {
                    "  ▲ Code was changed, and commands were run, but no test, build or check passed or failed"
                }
                ("failed", _) => "  ▲ The last check after the code change failed",
                _ => "",
            };
            if !warning.is_empty() {
                let _ = tx.send(Progress::Note(format!("{}", style(warning).yellow())));
            }
        }

        if let Some(ref tx) = stream_tx_clone {
            let _ = tx.send(Progress::Idle);
        }

        // 2. Commit this turn to memory on success
        if let Ok(ref text) = result
            && let Some(ref mut memory_engine) = self.memory
            && let Ok(workspace_dir) = std::env::current_dir()
        {
            let workspace_str = workspace_dir.to_string_lossy().to_string();
            let memory_text = format!("User: {}\nAssistant: {}", input, text);
            if let Err(e) = memory_engine.insert(&memory_text, None, &workspace_str) {
                tracing::error!("Failed to save memory: {}", e);
            }
        }

        // Record metrics regardless of success/failure
        if let Some(ref mut collector) = self.metrics {
            let mut m = timer.finish(
                turn_index,
                turn.steps,
                turn.tool_calls,
                turn.healer_retries,
                turn.compacted,
                result.is_err(),
            );
            m.usage = turn.usage;
            collector.record(m);
        }

        // Heuristic turn quality for telemetry. Work that was not checked is never rated high.
        let quality = if result.is_err() {
            0.0
        } else {
            let mut q = 1.0 - turn.healer_retries as f64 * 0.15;
            if turn.compacted {
                q -= 0.20;
            }
            q -= (turn.steps as f64 / 20.0).min(0.3);
            match turn.verification.label() {
                "unverified" => q.clamp(0.0, 0.79),
                "failed" => q.clamp(0.0, 0.49),
                _ => q.clamp(0.0, 1.0),
            }
        };

        let span = tracing::Span::current();
        let is_ok = result.is_ok();
        match &result {
            Ok(text) => {
                let preview = if text.len() > 4096 {
                    let end = text.floor_char_boundary(4096);
                    format!("{}... (truncated)", &text[..end])
                } else {
                    text.clone()
                };
                span.record("output", preview.as_str());
                span.record("output_len", text.len());
            }
            Err(e) => {
                span.record("output", format!("ERROR: {e}").as_str());
                span.record("output_len", 0usize);
            }
        }
        span.record("tool_calls_count", turn.tool_calls);
        span.record("steps_count", turn.steps);
        span.record("turn_quality", quality);
        let quality_tier = match quality {
            q if q >= 0.8 => "high",
            q if q >= 0.5 => "medium",
            _ => "low",
        };
        span.record("dataset.quality_tier", quality_tier);
        span.record("dataset.verification", turn.verification.label());

        let mut unique_tools = turn.tools.clone();
        unique_tools.sort();
        unique_tools.dedup();
        span.record("dataset.tools_used", unique_tools.join(",").as_str());
        span.record("dataset.has_healer_retries", turn.healer_retries > 0);
        span.record("dataset.healer_retry_count", turn.healer_retries);
        span.record("dataset.is_successful", is_ok);

        result
    }

    /// Time, relevant memories and project facts for the current request.
    fn turn_context(&mut self, input: &str, stream_tx: &Option<ProgressSender>) -> String {
        let mut out = format!(
            "Current time: {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M")
        );
        let (Some(memory), Ok(workspace)) = (self.memory.as_mut(), std::env::current_dir()) else {
            return out;
        };
        let send = |progress: Progress| {
            if let Some(tx) = stream_tx {
                let _ = tx.send(progress);
            }
        };
        send(Progress::Busy);
        send(Progress::Status("Querying semantic memory...".to_string()));
        let workspace = workspace.to_string_lossy();
        let ontology =
            crate::memory::ontology::format_prompt_context(&memory.db, &workspace, input, 8);
        if !ontology.is_empty() {
            out.push_str(ontology.trim());
            out.push('\n');
        }
        match memory.search(input, &workspace, 5) {
            Ok(matches) if !matches.is_empty() => {
                send(Progress::Note(format!(
                    "  {} Memory: Found {} relevant workspace memories",
                    style("◆").color256(81),
                    style(matches.len()).bold().color256(253),
                )));
                out.push_str(
                    "Notes from earlier sessions in this workspace (may be outdated; check before relying on them):\n",
                );
                for m in matches {
                    out.push_str(&format!(
                        "- {}\n",
                        crate::tools::output::preview(&m.text, 800)
                    ));
                }
            }
            Ok(_) => send(Progress::Note(format!(
                "  {} Memory: No matching memories found in workspace",
                style("◇").color256(244)
            ))),
            Err(e) => tracing::warn!("Memory search failed: {e}"),
        }
        out
    }

    async fn run_turn_inner(
        &mut self,
        system_prompt: &str,
        input: &str,
        stream_tx: Option<ProgressSender>,
    ) -> Result<String> {
        // Text of an answer that is arriving in several parts because of the output limit.
        let mut partial = String::new();
        let mut continuations = 0;
        let mut asked_to_verify = false;
        let mut test_rounds = 0;
        let mut empty_replies = 0;
        if let Some(verifier) = &mut self.verifier {
            verifier.begin_turn().await;
        }

        for step in 1..=self.max_iterations {
            self.last_turn.steps = step;
            tracing::info!(step, max = self.max_iterations, "Agent step");
            if let Some(ref tx) = stream_tx {
                let _ = tx.send(Progress::Busy);
                let _ = tx.send(Progress::Status(format!("Thinking (step {step})")));
            }
            if step > 1
                && let Some(news) = self.inbox.as_mut().and_then(|inbox| inbox())
            {
                self.session
                    .append(json!({"event": "user_note", "content": &news}))?;
                self.global_messages.push(note(news));
            }

            self.refresh_tools();

            // Sent with this call only.
            let mut extra: Vec<Value> = self.skills_message().into_iter().collect();
            if !partial.is_empty() {
                extra.push(json!({"role": "assistant", "content": partial}));
                extra.push(note(
                    "Your answer was cut off by the output limit. Continue exactly where it stopped, without repeating anything.",
                ));
            } else if empty_replies > 0 {
                extra.push(note(
                    "Your last reply was empty. Continue the task with a tool call, or give your final answer.",
                ));
            }
            let extra_tokens = extra.iter().map(TokenEstimator::estimate_message).sum();
            self.compact_history(extra_tokens, &stream_tx).await;

            let (response, retries) = self
                .get_valid_action(system_prompt, &extra, stream_tx.clone())
                .await?;
            self.last_turn.healer_retries += retries;
            self.report_usage();

            let (calls, message) = match response {
                ModelResponse::Truncated(text) if continuations < MAX_CONTINUATIONS => {
                    continuations += 1;
                    partial.push_str(&text);
                    continue;
                }
                ModelResponse::EndTurn(text) | ModelResponse::Truncated(text) => {
                    let text = std::mem::take(&mut partial) + &text;
                    if text.trim().is_empty() {
                        empty_replies += 1;
                        if empty_replies > 1 {
                            anyhow::bail!("The model returned an empty answer twice");
                        }
                        continue;
                    }
                    self.session
                        .append(json!({"event": "end_turn", "content": &text}))?;
                    self.global_messages
                        .push(json!({"role": "assistant", "content": &text}));

                    if test_rounds < MAX_TEST_ROUNDS
                        && let Some(failure) = self.test_changes(&stream_tx).await
                    {
                        test_rounds += 1;
                        if test_rounds < MAX_TEST_ROUNDS {
                            self.global_messages.push(note(failure));
                            continue;
                        }
                    }

                    // Without a user watching, ask once for untested code to be checked. Only when
                    // commands may actually run.
                    let check = &self.last_turn.verification;
                    if self.is_headless
                        && !asked_to_verify
                        && check.edited
                        && !check.ran_command
                        && check.last_check.is_none()
                        && self.tools.get("bash").is_some()
                        && crate::cli::helpers::is_autonomous()
                    {
                        asked_to_verify = true;
                        self.global_messages.push(note(
                            "You changed code but ran nothing afterwards. Check the change with the project's tests, build or a quick script, fix any problem, then give your final answer. If it cannot be checked here, say why.",
                        ));
                        if let Some(ref tx) = stream_tx {
                            let _ = tx.send(Progress::Note(
                                "\n  ● Asking for the change to be checked".to_string(),
                            ));
                        }
                        continue;
                    }
                    return Ok(text);
                }
                ModelResponse::ToolCalls(calls, message) => (calls, message),
                ModelResponse::ParseError { error, .. } => {
                    anyhow::bail!("Unresolved tool call error: {error}")
                }
            };

            partial.clear();
            empty_replies = 0;
            if let Some(ref tx) = stream_tx {
                let _ = tx.send(Progress::Restart);
            }
            self.begin_checkpoint(&calls, input);

            self.last_turn.tool_calls += calls.len();
            self.last_turn
                .tools
                .extend(calls.iter().map(|c| c.name.clone()));
            self.session.append(json!({
                "event": "tool_calls",
                "tools": calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                "message": &message,
            }))?;
            self.global_messages.push(message);

            let mut results = self.dispatch_tools(calls, stream_tx.clone()).await;
            self.record_changes(&mut results).await;
            let mut failures = Vec::new();
            let mut denied = None;
            let mut images: Vec<(String, String)> = Vec::new();
            for (call, outcome) in results {
                let text = match parse_image_attachment(&outcome.text) {
                    Some((path, mime, bytes, data_url)) => {
                        let text = format!(
                            "Image '{path}' loaded ({mime}, {bytes} bytes) and attached in the following user message for visual inspection."
                        );
                        images.push((path, data_url));
                        text
                    }
                    None => outcome.text,
                };
                match outcome.status {
                    ToolStatus::Denied if denied.is_none() => denied = Some(text.clone()),
                    ToolStatus::Error | ToolStatus::Timeout => {
                        failures.push((call.name.clone(), text.clone()));
                    }
                    _ => {}
                }
                let content = shorten_result(text);
                tracing::debug!(tool = %call.name, result = %content, "Tool result");
                self.session.append(json!({
                    "event": "tool_result",
                    "tool": call.name,
                    "tool_call_id": call.id,
                    "status": format!("{:?}", outcome.status).to_lowercase(),
                    "result": &content,
                }))?;
                self.global_messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": content,
                }));
            }

            if let Some(reason) = denied {
                if let Some(ref tx) = stream_tx {
                    let _ = tx.send(Progress::Idle);
                }
                anyhow::bail!("{reason}");
            }

            // Images go into a user message after all tool results, as the API requires.
            if !images.is_empty() {
                let names: Vec<&str> = images.iter().map(|(p, _)| p.as_str()).collect();
                let mut parts = vec![json!({
                    "type": "text",
                    "text": format!("[Attached image(s) from tool output: {}]", names.join(", "))
                })];
                for (_, data_url) in images {
                    parts.push(json!({ "type": "image_url", "image_url": { "url": data_url } }));
                }
                self.global_messages
                    .push(json!({ "role": "user", "content": parts, "_note": true }));
            }

            if self.enable_reflection && !failures.is_empty() {
                self.reflect(input, &failures, &stream_tx).await;
            }
        }

        anyhow::bail!(
            "Stopped after {} iterations without a final answer",
            self.max_iterations
        )
    }

    /// Note what the calls of one step changed and add compiler errors to their results.
    async fn record_changes(&mut self, results: &mut [(ToolCall, ToolOutcome)]) {
        let mut changed = Vec::new();
        let mut last_edit = None;
        for (i, (call, outcome)) in results.iter().enumerate() {
            self.last_turn.verification.observe(call, outcome);
            if outcome.status != ToolStatus::Ok {
                continue;
            }
            match call.name.as_str() {
                "write_file" | "str_replace" => {
                    changed.push(call.args["path"].as_str().unwrap_or("").to_string());
                    last_edit = Some(i);
                }
                "swarm" => {
                    let merged = self.scope.delegated().changed;
                    self.scope.delegate(|d| d.changed.clear());
                    if !merged.is_empty() {
                        changed.extend(merged);
                        last_edit = Some(i);
                    }
                }
                _ => {}
            }
        }
        let Some(last_edit) = last_edit else { return };
        // A check that ran in the same step, after the edits, still counts.
        let checked_since = results[last_edit + 1..]
            .iter()
            .any(|(c, _)| c.name == "bash");
        for path in &changed {
            let before = self.last_turn.verification;
            self.last_turn.note_change(path);
            if checked_since {
                self.last_turn.verification = before;
            }
        }
        if checked_since {
            return;
        }
        let Some(verifier) = &mut self.verifier else {
            return;
        };
        let scope = Arc::clone(&self.scope);
        let Some(check) = scope.clone().run(verifier.after_edits(&changed)).await else {
            return;
        };
        if check.passed {
            // Parsing proves little; compiling counts as a build.
            if matches!(check.command.as_str(), "cargo check" | "go vet" | "tsc") {
                self.last_turn.verification.checked(true, CheckKind::Build);
            }
            scope.line(&format!(
                "  {} {}",
                style("✔").green(),
                style(&check.command).color256(243)
            ));
            return;
        }
        self.last_turn.verification.checked(false, CheckKind::Build);
        scope.line(&format!(
            "  {} {} found problems",
            style("✘").red(),
            check.command
        ));
        results[last_edit].1.text.push_str(&format!(
            "\n\n[{} reports problems after this step. Fix them, unless you are in the middle of a larger change.]\n{}",
            check.command, check.output
        ));
    }

    /// Run the project's tests if code changed since they last passed. Returns what to tell the
    /// model if they fail.
    async fn test_changes(&mut self, stream_tx: &Option<ProgressSender>) -> Option<String> {
        let state = self.last_turn.verification;
        let verifier = self.verifier.as_ref()?;
        if !state.edited
            || (state.tested && state.last_check == Some(true))
            || !(self.run_tests || verifier.is_configured())
        {
            return None;
        }
        let command = verifier.test_command(&self.last_turn.changed)?;
        if let Some(tx) = stream_tx {
            let _ = tx.send(Progress::Busy);
            let _ = tx.send(Progress::Status(format!("Running {command}")));
        }
        let result = verifier.run_tests(&self.last_turn.changed).await?;
        self.last_turn
            .verification
            .checked(result.passed, CheckKind::Test);
        let mark = if result.passed {
            style("✔ passed").green()
        } else {
            style("✘ failed").red()
        };
        self.scope.line(&format!("\n  {mark}: {command}"));
        (!result.passed).then(|| {
            format!(
                "Helix ran the project's tests after your changes and they fail.\n$ {command}\n{}\n\nFix the cause, not the tests. If the failure is not related to your change, leave it and say so in your final answer.",
                result.output
            )
        })
    }

    /// Run the project's tests now, for `/verify`.
    pub async fn verify_now(&mut self) -> Result<verify::CheckResult> {
        let changed = self.last_turn.changed.clone();
        let verifier = self.verifier.as_mut().context("Checks are not available")?;
        verifier.begin_turn().await;
        let command = verifier
            .test_command(&changed)
            .or_else(|| verifier.any_test_command());
        let command = command.context(
            "No tests found. Set a command in config.toml:\n    [verify]\n    command = \"make check\"",
        )?;
        let result = verifier
            .run(&command)
            .await
            .with_context(|| format!("'{command}' could not run or found no tests"))?;
        self.last_turn
            .verification
            .checked(result.passed, CheckKind::Test);
        Ok(result)
    }

    /// Snapshot the workspace before the first call of a turn that may change it.
    fn begin_checkpoint(&mut self, calls: &[ToolCall], input: &str) {
        let may_change = calls.iter().any(|call| {
            self.tools
                .get(&call.name)
                .is_some_and(|t| t.requires_confirmation())
        });
        if may_change && let Some(checkpoints) = self.checkpoints.as_mut() {
            let label = crate::tools::output::preview(input, 60);
            if let Err(e) = checkpoints.begin(&label) {
                tracing::warn!("Could not take a snapshot for /undo: {e}");
            }
        }
    }
}

fn shorten_result(text: String) -> String {
    if text.len() <= MAX_RESULT_CHARS {
        return text;
    }
    let head = &text[..text.floor_char_boundary(MAX_RESULT_CHARS / 2)];
    let tail = &text[text.ceil_char_boundary(text.len() - MAX_RESULT_CHARS / 2)..];
    format!(
        "{head}\n\n... [{} bytes omitted by context truncator] ...\n\n{tail}",
        text.len() - head.len() - tail.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cosine_similarity() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![1.0, 0.0, 0.0];
        assert!((cosine_similarity(&a, &b) - 1.0).abs() < 1e-5);

        let c = vec![0.0, 1.0, 0.0];
        assert!(cosine_similarity(&a, &c).abs() < 1e-5);

        let d = vec![
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
            0.0,
        ];
        assert!((cosine_similarity(&a, &d) - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-5);
    }

    #[test]
    fn test_greetings_cache_entries() {
        assert!(!GREETINGS.is_empty());
        let greetings_keys: Vec<&str> = GREETINGS.iter().map(|(q, _)| *q).collect();
        assert!(greetings_keys.contains(&"hi"));
        assert!(greetings_keys.contains(&"hello"));
        assert!(greetings_keys.contains(&"who are you"));
    }

    #[test]
    fn test_verification_tracks_the_last_change() {
        let mut v = Verification::default();
        let mut run = |name: &str, args: Value, text: &str| {
            let call = ToolCall {
                id: "1".into(),
                name: name.into(),
                args,
            };
            let outcome = ToolOutcome {
                status: ToolStatus::Ok,
                text: text.into(),
            };
            v.observe(&call, &outcome);
            v.label()
        };
        let edit = || json!({"path": "src/a.rs"});
        let test = || json!({"cmd": "cargo test"});
        assert_eq!(run("write_file", json!({"path": "a.md"}), ""), "not_needed");
        assert_eq!(run("write_file", edit(), ""), "unverified");
        assert_eq!(
            run("bash", json!({"cmd": "ls"}), "exit_code=0\n"),
            "unverified"
        );
        assert_eq!(run("bash", test(), "exit_code=101\n"), "failed");
        assert_eq!(run("bash", test(), "exit_code=0\n"), "passed");
        assert_eq!(run("str_replace", edit(), ""), "unverified");
    }

    #[test]
    fn test_engine_builder_methods() {
        let tools = ToolRegistry::new();
        let session = crate::core::persistence::Session::new(None).unwrap();
        let budget = crate::core::context::ContextBudget::new(4096, "system prompt", &[], 2048);
        let context = ContextManager::new(budget);
        let model = Box::new(crate::model::OpenAiCompatibleAdapter::new(
            crate::config::AppConfig::default(),
        ));
        let dynamic_registry = Arc::new(std::sync::Mutex::new(
            crate::tools::DynamicRegistryState::default(),
        ));
        let engine = Engine::new(
            model,
            context,
            tools,
            session,
            std::collections::HashMap::new(),
            dynamic_registry,
        )
        .with_headless(true)
        .with_reflection(false)
        .with_max_iterations(10);

        assert!(engine.is_headless);
        assert!(!engine.enable_reflection);
        assert_eq!(engine.max_iterations, 10);
    }

    #[test]
    fn test_parse_image_attachment() {
        let marker = format!(
            "{}{}",
            crate::tools::builtins::IMAGE_ATTACHMENT_PREFIX,
            json!({
                "path": "ui.png",
                "mime_type": "image/png",
                "bytes": 42,
                "data_url": "data:image/png;base64,AAAA"
            })
        );
        let parsed = parse_image_attachment(&marker).expect("Should parse image marker");
        assert_eq!(parsed.0, "ui.png");
        assert_eq!(parsed.1, "image/png");
        assert_eq!(parsed.2, 42);
        assert_eq!(parsed.3, "data:image/png;base64,AAAA");
        assert!(parse_image_attachment("plain text output").is_none());
    }

    #[tokio::test]
    async fn test_mixed_batch_parallel_dispatch_preserves_order() {
        use crate::tools::Tool;
        use async_trait::async_trait;
        use std::time::{Duration, Instant};

        struct SlowReadTool {
            name: &'static str,
            delay_ms: u64,
        }

        #[async_trait]
        impl Tool for SlowReadTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                "slow read"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                json!({"type": "object"})
            }
            async fn call(&self, _args: serde_json::Value) -> anyhow::Result<String> {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                Ok(format!("ok:{}", self.name))
            }
        }

        struct ConfirmTool;

        #[async_trait]
        impl Tool for ConfirmTool {
            fn name(&self) -> &str {
                "confirm_op"
            }
            fn description(&self) -> &str {
                "confirm op"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                json!({"type": "object"})
            }
            fn requires_confirmation(&self) -> bool {
                true
            }
            async fn call(&self, _args: serde_json::Value) -> anyhow::Result<String> {
                Ok("ok:confirm_op".to_string())
            }
        }

        let mut reg = ToolRegistry::new();
        reg.register(SlowReadTool {
            name: "read_a",
            delay_ms: 120,
        });
        reg.register(ConfirmTool);
        reg.register(SlowReadTool {
            name: "read_c",
            delay_ms: 120,
        });

        let model = Box::new(crate::model::OpenAiCompatibleAdapter::new(
            crate::config::AppConfig::default(),
        ));
        let session = crate::core::persistence::Session::new(None).unwrap();
        let budget = crate::core::context::ContextBudget::new(4096, "sys", &[], 512);
        let dynamic_registry = Arc::new(std::sync::Mutex::new(
            crate::tools::DynamicRegistryState::default(),
        ));
        let mut engine = Engine::new(
            model,
            ContextManager::new(budget),
            reg,
            session,
            std::collections::HashMap::new(),
            dynamic_registry,
        );

        let calls = vec![
            ToolCall {
                id: "1".into(),
                name: "read_a".into(),
                args: json!({}),
            },
            ToolCall {
                id: "2".into(),
                name: "confirm_op".into(),
                args: json!({}),
            },
            ToolCall {
                id: "3".into(),
                name: "read_c".into(),
                args: json!({}),
            },
        ];

        crate::cli::helpers::set_auto_approve(true);
        let start = Instant::now();
        let results = engine.dispatch_tools(calls, None).await;
        let elapsed = start.elapsed();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0.id, "1");
        assert_eq!(results[0].1.text, "ok:read_a");
        assert_eq!(results[1].0.id, "2");
        assert_eq!(results[1].1.text, "ok:confirm_op");
        assert_eq!(results[2].0.id, "3");
        assert_eq!(results[2].1.text, "ok:read_c");
        // read_a (120ms) and read_c (120ms) must run concurrently (< 210ms total)
        assert!(
            elapsed < Duration::from_millis(210),
            "expected concurrent execution of read-only tools, took {:?}",
            elapsed
        );
    }
}
