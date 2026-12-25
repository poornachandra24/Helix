#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::too_many_arguments,
    clippy::for_kv_map
)]

use anyhow::Result;
use console::style;
use owo_colors::OwoColorize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tracing::Instrument;

use super::context::ContextManager;
use super::metrics::{MetricsCollector, TurnTimer};
use super::persistence::Session;
use crate::model::{ModelAdapter, ModelResponse, ToolCall};
use crate::tools::ToolRegistry;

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
        "I am Helix, a local, high-performance, tool-calling AI agent built in Rust.",
    ),
    ("who are you", "I am Helix, your local AI coding assistant."),
    (
        "what is this",
        "This is Helix, an autonomous coding agent harness designed to run with local or cloud LLMs.",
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

/// Main autonomous agent execution engine coordinating planning loops, tool dispatch,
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
        }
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

    pub fn scratchpad_path(&self) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("helix_scratchpad_{}.md", self.session.id))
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
        self.model = new_model;
        self.context = new_context;
    }

    // ──────────────────────────────────────────────
    // Internal helpers
    // ──────────────────────────────────────────────

    /// Attempt to get a valid (non-parse-error) response, retrying via the
    /// Local Healer on malformed tool JSON.
    ///
    /// Returns `(response, retries_used)` so the caller can record healer activity.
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
        &self,
        system_prompt: &str,
        global_messages: &[Value],
        stream_tx: Option<UnboundedSender<String>>,
    ) -> Result<(ModelResponse, usize)> {
        let tools = self.tools.descriptors();
        let mut local_messages = global_messages.to_vec();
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
                ModelResponse::ToolCalls(..) | ModelResponse::EndTurn(_) => {
                    return Ok((response, retries_used));
                }
                ModelResponse::ParseError { raw_text, error } => {
                    if let Some(ref tx_val) = stream_tx {
                        let _ = tx_val.send("\x1b[R".to_string());
                    }
                    println!("⚠️  {}", style("[Syntax Error: Auto-healing...]").yellow());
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

    /// Dispatch all tool calls with mixed-batch parallelism:
    /// - Read-only tools (`!requires_confirmation`) run concurrently via `tokio::spawn`.
    /// - Tools that require confirmation run sequentially in their original order so
    ///   interactive prompts never interleave and mutations remain deterministic.
    /// - Results are always returned in the exact original `calls` order.
    ///
    /// Returns `(results, total_tool_count)`.
    async fn dispatch_tools(
        &self,
        calls: Vec<ToolCall>,
        stream_tx: Option<UnboundedSender<String>>,
    ) -> (Vec<(ToolCall, String)>, usize) {
        const TOOL_TIMEOUT_SECS: u64 = 300;
        let total = calls.len();

        let mut parallel_calls: Vec<(usize, ToolCall)> = Vec::new();
        let mut serial_calls: Vec<(usize, ToolCall)> = Vec::new();

        for (idx, call) in calls.into_iter().enumerate() {
            let requires_confirm = self
                .tools
                .get(&call.name)
                .map(|t| t.requires_confirmation())
                .unwrap_or(false);
            if requires_confirm {
                serial_calls.push((idx, call));
            } else {
                parallel_calls.push((idx, call));
            }
        }

        let mut ordered_results: Vec<Option<(ToolCall, String)>> = vec![None; total];

        // 1. Run all read-only tools concurrently via tokio::spawn
        if !parallel_calls.is_empty() {
            if let Some(ref tx) = stream_tx {
                let _ = tx.send("\x02".to_string());
                if parallel_calls.len() == 1 {
                    let _ = tx.send(format!("\x1b[SExecuting {}...", parallel_calls[0].1.name));
                } else {
                    let _ = tx.send(format!(
                        "\x1b[SRunning {} read-only tools concurrently...",
                        parallel_calls.len()
                    ));
                }
            }

            let mut handles = Vec::with_capacity(parallel_calls.len());
            for (idx, call) in parallel_calls {
                let name = call.name.clone();
                let args = call.args.clone();
                let id = call.id.clone();
                let registry = Arc::clone(&self.tools);

                let tool_span = tracing::info_span!(
                    "tool_call",
                    tool.name = %name,
                    tool.id = %id,
                    tool.args = %args,
                    tool.success = tracing::field::Empty,
                    tool.output = tracing::field::Empty,
                    tool.error = tracing::field::Empty,
                    dataset.is_training_signal = true,
                );
                let span_for_instrument = tool_span.clone();

                handles.push(tokio::spawn(
                    async move {
                        let dispatch_res = tokio::time::timeout(
                            std::time::Duration::from_secs(TOOL_TIMEOUT_SECS),
                            registry.dispatch(&name, args),
                        )
                        .await;
                        let (res, is_ok) = match dispatch_res {
                            Ok(Ok(r)) => (r, true),
                            Ok(Err(e)) => (format!("Error in tool '{}': {}", name, e), false),
                            Err(_) => (
                                format!(
                                    "Error in tool '{}': timed out after {}s",
                                    name, TOOL_TIMEOUT_SECS
                                ),
                                false,
                            ),
                        };
                        tool_span.record("tool.success", is_ok);
                        if !is_ok {
                            tool_span.record("tool.error", res.as_str());
                        }
                        let preview = if res.len() > 2048 {
                            format!("{}... (truncated)", &res[..res.floor_char_boundary(2048)])
                        } else {
                            res.clone()
                        };
                        tool_span.record("tool.output", preview.as_str());
                        (idx, call, res)
                    }
                    .instrument(span_for_instrument),
                ));
            }

            for handle in handles {
                match handle.await {
                    Ok((idx, call, res)) => {
                        ordered_results[idx] = Some((call, res));
                    }
                    Err(e) => {
                        tracing::error!("Parallel tool task join error: {}", e);
                    }
                }
            }
        }

        // 2. Run confirmation/mutating tools sequentially in original order
        for (idx, call) in serial_calls {
            if let Some(ref tx) = stream_tx {
                let _ = tx.send("\x03".to_string());
            }

            let tool_span = tracing::info_span!(
                "tool_call",
                tool.name = %call.name,
                tool.id = %call.id,
                tool.args = %call.args,
                tool.success = tracing::field::Empty,
                tool.output = tracing::field::Empty,
                tool.error = tracing::field::Empty,
                dataset.is_training_signal = true,
            );

            let (result, is_ok) = {
                let span_clone = tool_span.clone();
                async {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(TOOL_TIMEOUT_SECS),
                        self.tools.dispatch(&call.name, call.args.clone()),
                    )
                    .await
                    {
                        Ok(Ok(r)) => (r, true),
                        Ok(Err(e)) => (format!("Error in tool '{}': {}", call.name, e), false),
                        Err(_) => (
                            format!(
                                "Error in tool '{}': timed out after {}s",
                                call.name, TOOL_TIMEOUT_SECS
                            ),
                            false,
                        ),
                    }
                }
                .instrument(span_clone)
                .await
            };

            tool_span.record("tool.success", is_ok);
            if !is_ok {
                tool_span.record("tool.error", result.as_str());
            }
            let preview = if result.len() > 2048 {
                format!(
                    "{}... (truncated)",
                    &result[..result.floor_char_boundary(2048)]
                )
            } else {
                result.clone()
            };
            tool_span.record("tool.output", preview.as_str());

            ordered_results[idx] = Some((call, result));
        }

        let results = ordered_results.into_iter().flatten().collect();
        (results, total)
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
        stream_tx: Option<UnboundedSender<String>>,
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
        )
    )]
    pub async fn run_turn_with_images(
        &mut self,
        system_prompt: &str,
        input: &str,
        images: &[String],
        stream_tx: Option<UnboundedSender<String>>,
    ) -> Result<String> {
        let turn_index = self.metrics.as_ref().map(|m| m.turn_count()).unwrap_or(0);
        tracing::Span::current().record("turn", turn_index);
        let timer = TurnTimer::start(input);

        // Per-turn counters — accumulated across all steps in this turn
        let mut turn_tool_calls: usize = 0;
        let mut turn_healer_retries: usize = 0;
        let mut turn_compaction_fired = false;
        let mut turn_steps: usize = 0;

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
                let _ = tx.send("\x03".to_string());
                for token in response.split_inclusive(char::is_whitespace) {
                    let _ = tx.send(token.to_string());
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                let _ = tx.send("\x04".to_string());
            }

            self.global_messages
                .push(json!({"role": "assistant", "content": response}));
            self.session
                .append(json!({"event": "assistant_output", "content": response}))?;

            // Commit to memory
            if let Some(ref mut memory_engine) = self.memory
                && let Ok(workspace_dir) = std::env::current_dir()
            {
                let workspace_str = workspace_dir.to_string_lossy().to_string();
                let memory_text = format!("User: {}\nAssistant: {}", input, response);
                let _ = memory_engine.insert(&memory_text, None, &workspace_str);
            }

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

        let user_content = if images.is_empty() {
            json!(input)
        } else {
            build_user_content_with_images(input, images)?
        };
        self.global_messages
            .push(json!({"role": "user", "content": user_content}));
        self.session.append(
            json!({"event": "user_input", "content": input, "images_count": images.len()}),
        )?;

        // Ensure no stale scratchpad is left over at the start of the turn.
        // It will be dynamically re-initialized in run_turn_inner if the agent calls any tools.
        let _ = std::fs::remove_file(self.scratchpad_path());

        // 1. Retrieve relevant workspace memories and append them to the system prompt
        let mut final_system_prompt = system_prompt.to_string();
        let current_time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        final_system_prompt.push_str(&format!(
            "\n\n### SYSTEM TEMPORAL CONTEXT:\n- Current Local Time: {}\n",
            current_time
        ));
        let mut retrieved_texts = Vec::new();
        if let Some(ref mut memory_engine) = self.memory {
            if let Some(ref tx) = stream_tx {
                let _ = tx.send("\x02".to_string());
                let _ = tx.send("\x1b[SQuerying semantic memory...".to_string());
            }
            if let Ok(workspace_dir) = std::env::current_dir() {
                let workspace_str = workspace_dir.to_string_lossy().to_string();
                if let Ok(matches) = memory_engine.search(input, &workspace_str, 5) {
                    if !matches.is_empty() {
                        if let Some(ref tx) = stream_tx {
                            let bullet = style("◆").color256(81);
                            let msg = format!(
                                "  {} Memory: Found {} relevant workspace memories",
                                bullet,
                                style(matches.len()).bold().color256(253),
                            );
                            let _ = tx.send(format!("\x1b[T{}", msg));
                        }
                        let mut memory_str =
                            String::from("\n\n### RELEVANT MEMORIES (from this workspace):\n");
                        for m in matches {
                            memory_str
                                .push_str(&format!("- {} (similarity: {:.2})\n", m.text, m.score));
                            retrieved_texts.push(m.text.clone());
                        }
                        final_system_prompt.push_str(&memory_str);
                    } else if let Some(ref tx) = stream_tx {
                        let bullet = style("◇").color256(244);
                        let msg = format!(
                            "  {} Memory: No matching memories found in workspace",
                            bullet
                        );
                        let _ = tx.send(format!("\x1b[T{}", msg));
                    }
                }
            }
        }

        let mut executed_tools = Vec::new();
        let stream_tx_clone = stream_tx.clone();
        let result = self
            .run_turn_inner(
                &final_system_prompt,
                input,
                stream_tx,
                &mut turn_steps,
                &mut turn_tool_calls,
                &mut turn_healer_retries,
                &mut turn_compaction_fired,
                &mut executed_tools,
            )
            .await;

        if !executed_tools.is_empty() {
            if let Some(ref tx) = stream_tx_clone {
                let mut counts = std::collections::HashMap::new();
                for t in &executed_tools {
                    *counts.entry(t).or_insert(0) += 1;
                }
                let mut parts = Vec::new();
                for (name, count) in counts {
                    if count > 1 {
                        parts.push(format!("{} ({})", name, count));
                    } else {
                        parts.push(name.clone());
                    }
                }
                parts.sort();
                let summary = format!(
                    "  ● [Executed {} tool{}: {}]",
                    executed_tools.len(),
                    if executed_tools.len() > 1 { "s" } else { "" },
                    parts.join(", ")
                );
                let _ = tx.send(format!("\x1b[T{}", style(summary).color256(243)));
            }
        }

        if let Some(ref tx) = stream_tx_clone {
            let _ = tx.send("\x04".to_string());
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
            let m = timer.finish(
                turn_index,
                turn_steps,
                turn_tool_calls,
                turn_healer_retries,
                turn_compaction_fired,
                result.is_err(),
            );
            collector.record(m);
        }

        // Compute plain heuristic turn quality for Logfire telemetry / dataset.quality_tier
        let recorded_quality: Option<f32> = {
            let mut quality = 1.0f32;
            quality -= (turn_healer_retries as f32) * 0.15;
            if turn_compaction_fired {
                quality -= 0.20;
            }
            let step_penalty = (turn_steps as f32 / 20.0).min(0.3);
            quality -= step_penalty;
            if result.is_err() {
                quality = 0.0;
            }
            Some(quality.clamp(0.0, 1.0))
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
        span.record("tool_calls_count", turn_tool_calls);
        span.record("steps_count", turn_steps);
        if let Some(q) = recorded_quality {
            span.record("turn_quality", q as f64);
        }

        let quality_tier = match recorded_quality {
            Some(q) if q >= 0.8 => "high",
            Some(q) if q >= 0.5 => "medium",
            Some(_) => "low",
            None => {
                if is_ok && turn_healer_retries == 0 {
                    "high"
                } else if is_ok {
                    "medium"
                } else {
                    "low"
                }
            }
        };
        span.record("dataset.quality_tier", quality_tier);

        let mut unique_tools = executed_tools.clone();
        unique_tools.sort();
        unique_tools.dedup();
        let tools_used = unique_tools.join(",");
        span.record("dataset.tools_used", tools_used.as_str());

        span.record("dataset.has_healer_retries", turn_healer_retries > 0);
        span.record("dataset.healer_retry_count", turn_healer_retries);
        span.record("dataset.is_successful", is_ok);

        let _ = std::fs::remove_file(self.scratchpad_path());
        result
    }

    async fn run_turn_inner(
        &mut self,
        system_prompt: &str,
        input: &str,
        stream_tx: Option<UnboundedSender<String>>,
        steps_out: &mut usize,
        tool_calls_out: &mut usize,
        healer_retries_out: &mut usize,
        compaction_fired_out: &mut bool,
        executed_tools: &mut Vec<String>,
    ) -> Result<String> {
        for step in 1..=self.max_iterations {
            *steps_out = step;
            tracing::info!(step, max = self.max_iterations, "Agent step");

            if let Some(ref tx) = stream_tx {
                let _ = tx.send(format!("\x1b[SWorking (step {})...", step));
            }

            let (compacted, was_compacted) =
                self.context.compact_if_needed(self.global_messages.clone());
            if was_compacted {
                *compaction_fired_out = true;
                tracing::info!("Context compacted at step {}", step);
                if let Some(ref tx) = stream_tx {
                    let msg = "  Compact: shrinking message history".to_string();
                    let _ = tx.send(format!("\x1b[T{}", msg));
                }
            }
            self.global_messages = compacted;

            // Check if dynamic registry state has changed
            let mut rebuilt_tools = None;
            {
                let mut state = self.dynamic_registry.lock().unwrap();
                if state.changed {
                    state.changed = false;
                    let mut new_tools = ToolRegistry::new();
                    // Register all core tools
                    for (_name, tool) in &self.core_tools {
                        new_tools.register_arc(tool.clone());
                    }
                    // Register all active MCP tools (never allow shadowing core built-ins)
                    for active_t in &state.active_tools {
                        if self.core_tools.contains_key(active_t) {
                            tracing::warn!(
                                tool = %active_t,
                                "Ignoring MCP tool that collides with a core built-in tool"
                            );
                            continue;
                        }
                        if let Some(tool) = state.all_mcp_tools.get(active_t) {
                            new_tools.register_arc(tool.clone());
                        }
                    }
                    rebuilt_tools = Some(new_tools);
                }
            }
            if let Some(new_tools) = rebuilt_tools {
                self.update_tools(new_tools);
            }

            // Dynamic workspace scratchpad injection
            let mut step_system_prompt = system_prompt.to_string();
            // Append dynamically active skills
            {
                let state = self.dynamic_registry.lock().unwrap();
                let mut skill_sections = Vec::new();
                for active_s in &state.active_skills {
                    if let Some(content) = state.all_skills.get(active_s) {
                        skill_sections.push(format!(
                            "--- Skill: {} ---\n{}",
                            active_s,
                            content.trim()
                        ));
                    }
                }
                if !skill_sections.is_empty() {
                    step_system_prompt.push_str(&format!(
                        "\n\nYou have the following domain-specific skills loaded in your context:\n{}",
                        skill_sections.join("\n\n")
                    ));
                }
            }

            if let Ok(scratchpad_content) = std::fs::read_to_string(self.scratchpad_path()) {
                if !scratchpad_content.trim().is_empty() {
                    step_system_prompt.push_str(&format!(
                        "\n\n### ACTIVE WORKSPACE SCRATCHPAD & PLANNING LOG:\n{}\n",
                        scratchpad_content
                    ));
                }
            }

            let tx = stream_tx.clone();
            let (response, retries) = self
                .get_valid_action(&step_system_prompt, &self.global_messages, tx)
                .await?;
            *healer_retries_out += retries;

            match response {
                ModelResponse::EndTurn(text) => {
                    self.session
                        .append(json!({"event": "end_turn", "content": &text}))?;
                    self.global_messages
                        .push(json!({"role": "assistant", "content": &text}));

                    return Ok(text);
                }

                ModelResponse::ToolCalls(calls, raw_msg) => {
                    if let Some(ref tx) = stream_tx {
                        let _ = tx.send("\x1b[R".to_string());
                    }
                    // Initialize the workspace scratchpad on the fly in temp dir when the first tool is called
                    let sp_path = self.scratchpad_path();
                    if !sp_path.exists() {
                        let scratchpad_header = format!(
                            "# Helix Scratchpad & Planning Log\n\n**Current Goal**: {}\n",
                            input
                        );
                        let _ = std::fs::write(&sp_path, &scratchpad_header);
                    }
                    for call in &calls {
                        executed_tools.push(call.name.clone());
                    }

                    self.global_messages.push(raw_msg);

                    self.session.append(json!({
                        "event": "tool_calls",
                        "tools": calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>()
                    }))?;

                    let (results, dispatched) = self.dispatch_tools(calls, stream_tx.clone()).await;
                    *tool_calls_out += dispatched;

                    let mut step_failures = Vec::new();
                    let mut pending_images: Vec<(String, String)> = Vec::new();
                    for (call, raw_result) in results {
                        let result = if let Some((path, mime, bytes, data_url)) =
                            parse_image_attachment(&raw_result)
                        {
                            pending_images.push((path.clone(), data_url));
                            format!(
                                "Image '{}' loaded ({}, {} bytes) and attached in the following user message for visual inspection.",
                                path, mime, bytes
                            )
                        } else {
                            raw_result
                        };

                        tracing::debug!(tool = %call.name, result = %result, "Tool result");
                        self.session.append(json!({
                            "event": "tool_result",
                            "tool":   call.name,
                            "result": &result,
                        }))?;

                        if result.contains("User denied ") {
                            if let Some(ref tx) = stream_tx {
                                let _ = tx.send("\x03".to_string());
                            }
                            anyhow::bail!("Action authorization denied by user.");
                        }

                        let is_failure = result.contains("Error")
                            || result.contains("failed")
                            || result.contains("permission denied");
                        if is_failure {
                            step_failures.push((call.name.clone(), result.clone()));
                        }

                        // Truncate massively long tool outputs to prevent context window overflow / 500 errors
                        let max_chars = 16_000;
                        let content = if result.len() > max_chars {
                            let head_end = result.floor_char_boundary(max_chars / 2);
                            let tail_start =
                                result.ceil_char_boundary(result.len() - (max_chars / 2));
                            let head = &result[..head_end];
                            let tail = &result[tail_start..];
                            let omitted = result.len() - (head.len() + tail.len());
                            format!(
                                "{}\n\n... [{} bytes omitted by context truncator] ...\n\n{}",
                                head, omitted, tail
                            )
                        } else {
                            result.clone()
                        };

                        self.global_messages.push(json!({
                            "role":         "tool",
                            "tool_call_id": call.id,
                            "content":      content,
                        }));
                    }

                    // Append any tool-loaded images as a multimodal user message AFTER all tool responses
                    // so OpenAI Chat Completions tool_call_id ordering invariants are preserved.
                    if !pending_images.is_empty() {
                        let names: Vec<&str> =
                            pending_images.iter().map(|(p, _)| p.as_str()).collect();
                        let mut parts = vec![json!({
                            "type": "text",
                            "text": format!("[Attached image(s) from tool output: {}]", names.join(", "))
                        })];
                        for (_, data_url) in pending_images {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": data_url }
                            }));
                        }
                        self.global_messages.push(json!({
                            "role": "user",
                            "content": parts
                        }));
                    }
                    // Self-Correction & Planning Reflection logic
                    // Only run reflection if enabled and an error actually occurred, avoiding 2x inference tax on successful steps
                    let sp_path = self.scratchpad_path();
                    let scratchpad_exists = sp_path.exists();
                    let is_error_reflection = !step_failures.is_empty();
                    if self.enable_reflection && scratchpad_exists && is_error_reflection {
                        // 1. Send warning/status to the user
                        if let Some(ref tx) = stream_tx {
                            let status_msg = if is_error_reflection {
                                format!(
                                    "    [Self-Correction] Failure detected in '{}'. Reflecting...",
                                    style(&step_failures[0].0).cyan()
                                )
                            } else {
                                format!(
                                    "    [Planning] Step {} completed. Updating planning logs...",
                                    step
                                )
                            };
                            let _ = tx.send(format!("\x1b[T{}", status_msg));
                        }

                        // 2. Build the user prompt for reflection
                        let user_content = if is_error_reflection {
                            let mut failures_str = String::new();
                            for (tool_name, error_msg) in &step_failures {
                                failures_str.push_str(&format!(
                                    "Tool '{}' failed with error:\n{}\n\n",
                                    tool_name, error_msg
                                ));
                            }
                            format!(
                                "Here are the failures that just occurred:\n{}\nPlease reflect on these and output the JSON correction plan.",
                                failures_str
                            )
                        } else {
                            "Analyze the tools run and their results in this step. Reflect on progress and output the JSON planning/correction plan to guide the next steps.".to_string()
                        };

                        let reflection_system_prompt = "You are an autonomous AI agent's internal Self-Correction & Planning system. \
                            Analyze the progress of the turn and formulate/update the plan. \
                            Analyze in terms of the following principles:\n\
                            1. Current State: What is the current state of files, progress, and errors?\n\
                            2. Target State: What is the final target condition to resolve the goal?\n\
                            3. Strategy & Gap: How does the strategy close the gap between current and target state?\n\n\
                            Important Tips for Strategies:\n\
                            - Never perform recursive directory searches on binary/build directories (like 'target/', '.git/', or 'node_modules/'). Always restrict grep/find commands to specific directories (e.g. 'src/', 'tests/').\n\
                            - Double check path names and tool arguments before calling tools.\n\n\
                            Output ONLY a JSON object in the following format, with no conversational text or preamble:\n\
                            {\n\
                              \"current_state\": \"1-sentence summary of current state and progress/failures\",\n\
                              \"target_state\": \"1-sentence summary of the target state\",\n\
                              \"strategy_to_close_gap\": \"1-sentence plan to close the gap\",\n\
                              \"next_steps\": [\"Step 1 description\", \"Step 2 description\"]\n\
                            }";

                        let mut reflection_messages = self.global_messages.clone();
                        reflection_messages.push(json!({
                            "role": "user",
                            "content": user_content
                        }));

                        // Call model without tools
                        if let Ok(model_response) = self
                            .model
                            .call(
                                reflection_system_prompt,
                                &reflection_messages,
                                vec![], // No tools for reflection
                                None,
                            )
                            .await
                        {
                            if let ModelResponse::EndTurn(ref reflection_text) = model_response {
                                if let Ok(parsed) =
                                    serde_json::from_str::<Value>(reflection_text.trim())
                                {
                                    let current_state =
                                        parsed["current_state"].as_str().unwrap_or("");
                                    let target_state =
                                        parsed["target_state"].as_str().unwrap_or("");
                                    let strategy_to_close_gap =
                                        parsed["strategy_to_close_gap"].as_str().unwrap_or("");
                                    let next_steps = parsed["next_steps"].as_array();

                                    if let Some(ref tx) = stream_tx {
                                        let trace_header = format!(
                                            "  {} {}",
                                            style("▼").purple().bold(),
                                            style("Thinking Process (Self-Correction & Planning)")
                                                .purple()
                                                .dimmed()
                                        );
                                        let _ = tx.send(format!("\x1b[T{}", trace_header));
                                        let _ = tx.send(format!(
                                            "\x1b[T    {} Current State: {}",
                                            style("├─").purple().dimmed(),
                                            style(current_state).color256(246)
                                        ));
                                        let _ = tx.send(format!(
                                            "\x1b[T    {} Target State:  {}",
                                            style("├─").purple().dimmed(),
                                            style(target_state).color256(246)
                                        ));
                                        let _ = tx.send(format!(
                                            "\x1b[T    {} Gap/Strategy:  {}",
                                            style("├─").purple().dimmed(),
                                            style(strategy_to_close_gap).color256(246)
                                        ));
                                        if let Some(steps) = next_steps {
                                            let steps_str: Vec<String> = steps
                                                .iter()
                                                .map(|s| format!("'{}'", s.as_str().unwrap_or("")))
                                                .collect();
                                            let _ = tx.send(format!(
                                                "\x1b[T    {} Next Steps:   [{}]",
                                                style("└─").purple().dimmed(),
                                                style(steps_str.join(", ")).color256(246)
                                            ));
                                        }
                                        let _ = tx.send("\x1b[T".to_string());
                                    }

                                    let mut next_steps_md = String::new();
                                    if let Some(steps) = next_steps {
                                        for s in steps {
                                            next_steps_md.push_str(&format!(
                                                "  - {}\n",
                                                s.as_str().unwrap_or("")
                                            ));
                                        }
                                    }
                                    let reflection_section = format!(
                                        "\n## Latest Planning & Correction Reflection\n\
                                         - **Current State**: {}\n\
                                         - **Target State**: {}\n\
                                         - **Strategy to Close Gap**: {}\n\
                                         - **Proposed Next Steps**:\n{}\n",
                                        current_state,
                                        target_state,
                                        strategy_to_close_gap,
                                        next_steps_md
                                    );

                                    let clean_scratchpad = format!(
                                        "# Helix Scratchpad & Planning Log\n\n\
                                         **Current Goal**: {}\n\n\
                                         {}\n",
                                        input, reflection_section
                                    );
                                    let _ =
                                        std::fs::write(self.scratchpad_path(), clean_scratchpad);

                                    let guidance_msg = format!(
                                        "[System Note - Self-Correction Strategy]:\nCurrent State: {}\nTarget State: {}\nStrategy: {}\nFollow this strategy to close the gap.",
                                        current_state, target_state, strategy_to_close_gap
                                    );
                                    self.global_messages.push(json!({
                                        "role": "user",
                                        "content": guidance_msg
                                    }));
                                } else {
                                    if let Some(ref tx) = stream_tx {
                                        let trace_header = format!(
                                            "  {} {}",
                                            style("▼").purple().bold(),
                                            style("Thinking Process (Raw Trace)").purple().dimmed()
                                        );
                                        let _ = tx.send(format!("\x1b[T{}", trace_header));
                                        for line in reflection_text.trim().lines() {
                                            let _ = tx.send(format!(
                                                "\x1b[T    {} {}",
                                                style("│").purple().dimmed(),
                                                style(line).color256(246)
                                            ));
                                        }
                                        let _ = tx.send("\x1b[T".to_string());
                                    }

                                    let clean_scratchpad = format!(
                                        "# Helix Scratchpad & Planning Log\n\n\
                                         **Current Goal**: {}\n\n\
                                         ## Latest Self-Correction Reflection\n\
                                         {}\n",
                                        input,
                                        reflection_text.trim()
                                    );
                                    let _ =
                                        std::fs::write(self.scratchpad_path(), clean_scratchpad);

                                    let guidance_msg = format!(
                                        "[System Note - Self-Correction Strategy]:\n{}",
                                        reflection_text.trim()
                                    );
                                    self.global_messages.push(json!({
                                        "role": "user",
                                        "content": guidance_msg
                                    }));
                                }
                            }
                        }
                    }
                }

                ModelResponse::ParseError { .. } => {
                    unreachable!("Healer should have resolved this")
                }
            }
        }

        anyhow::bail!(
            "Stopped after {} iterations without a final answer",
            self.max_iterations
        )
    }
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
    fn test_scratchpad_path_format() {
        let tools = ToolRegistry::new();
        let session = crate::core::persistence::Session::new(Some("test_session_12345")).unwrap();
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
        );

        let path = engine.scratchpad_path();
        assert!(
            path.to_string_lossy()
                .contains("helix_scratchpad_test_session_12345.md")
        );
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
        let engine = Engine::new(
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

        let start = Instant::now();
        let (results, count) = engine.dispatch_tools(calls, None).await;
        let elapsed = start.elapsed();

        assert_eq!(count, 3);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0.id, "1");
        assert_eq!(results[0].1, "ok:read_a");
        assert_eq!(results[1].0.id, "2");
        assert_eq!(results[1].1, "ok:confirm_op");
        assert_eq!(results[2].0.id, "3");
        assert_eq!(results[2].1, "ok:read_c");
        // read_a (120ms) and read_c (120ms) must run concurrently (< 210ms total)
        assert!(
            elapsed < Duration::from_millis(210),
            "expected concurrent execution of read-only tools, took {:?}",
            elapsed
        );
    }
}
