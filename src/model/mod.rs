//! # Model Adapters & Provider Integration Layer
//!
//! This module provides abstractions and adapters to interact with OpenAI-compatible API providers,
//! Ollama native endpoints, and other LLMs. It defines the [`ModelAdapter`] trait and handles request
//! payload generation, response parsing (including streaming and Markdown fallback), and reasoning parameters.

pub mod registry;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt;

use crate::core::progress::{Progress, ProgressSender};
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::config::{ApiFormat, AppConfig, Provider};
use crate::tools::ToolDescriptor;

// ──────────────────────────────────────────────
// Domain types
// ──────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ToolCall {
    /// The tool_call_id from the API response (for structured tool-result messages).
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug)]
pub enum ModelResponse {
    /// One or more tool invocations requested by the model.
    ToolCalls(Vec<ToolCall>, Value),
    /// The model has finished and returned a final answer.
    EndTurn(String),
    /// The answer was cut off by the output token limit; the text is what arrived so far.
    Truncated(String),
    /// The model returned malformed tool-call JSON — triggers the Local Healer.
    ParseError { raw_text: String, error: String },
}

/// Token counts reported by the provider. Zero when a provider does not report them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    /// The part of `input` that was served from the provider's prompt cache.
    pub cached: u64,
}

impl TokenUsage {
    pub fn add(&mut self, other: TokenUsage) {
        self.input += other.input;
        self.output += other.output;
        self.cached += other.cached;
    }

    /// Usage accumulated since an earlier reading.
    pub fn since(self, earlier: TokenUsage) -> TokenUsage {
        TokenUsage {
            input: self.input.saturating_sub(earlier.input),
            output: self.output.saturating_sub(earlier.output),
            cached: self.cached.saturating_sub(earlier.cached),
        }
    }

    fn from_response(resp: &Value, format: &ApiFormat) -> Option<Self> {
        let read = |v: &Value| v.as_u64().unwrap_or(0);
        match format {
            ApiFormat::OpenAiCompatible => {
                let usage = resp.get("usage").filter(|u| u.is_object())?;
                Some(Self {
                    input: read(&usage["prompt_tokens"]),
                    output: read(&usage["completion_tokens"]),
                    cached: read(&usage["prompt_tokens_details"]["cached_tokens"]),
                })
            }
            ApiFormat::OllamaNative => {
                resp.get("eval_count")?;
                Some(Self {
                    input: read(&resp["prompt_eval_count"]),
                    output: read(&resp["eval_count"]),
                    cached: 0,
                })
            }
        }
    }
}

// ──────────────────────────────────────────────
// ModelAdapter trait
// ──────────────────────────────────────────────

/// Abstraction over any LLM backend.
/// Implement this trait to add a new provider without touching `Engine`.
#[async_trait]
pub trait ModelAdapter: Send + Sync {
    /// Send a chat request and return a structured response.
    /// If `stream_tx` is `Some`, text tokens are sent through the channel
    /// as they arrive (only for `EndTurn` responses; tool calls are not streamed).
    async fn call(
        &self,
        system_prompt: &str,
        messages: &[Value],
        tools: Vec<ToolDescriptor>,
        stream_tx: Option<ProgressSender>,
    ) -> Result<ModelResponse>;

    fn provider_name(&self) -> &str;
    fn model_name(&self) -> &str;
    fn set_thinking_level(&self, _level: Option<String>) {}
    /// Tell the backend how large a context Helix budgets for.
    fn set_context_window(&self, _tokens: usize) {}
    /// Tokens used by every call made through this adapter so far.
    fn usage(&self) -> TokenUsage {
        TokenUsage::default()
    }
}

// ──────────────────────────────────────────────
// OpenAI-compatible adapter (default)
// ──────────────────────────────────────────────

pub struct OpenAiCompatibleAdapter {
    pub config: AppConfig,
    client: Client,
    resolved_provider: tokio::sync::Mutex<Option<Provider>>,
    thinking_level: std::sync::RwLock<Option<String>>,
    context_window: AtomicUsize,
    usage: std::sync::Mutex<TokenUsage>,
    /// Optional request fields this provider has rejected; not sent again.
    rejected_fields: std::sync::RwLock<Vec<&'static str>>,
}

/// Request fields that are useful but not essential. If a provider answers 400 naming one of
/// them, the request is repeated without it.
const OPTIONAL_FIELDS: [&str; 3] = ["stream_options", "temperature", "reasoning_effort"];

/// Fields starting with `_` are Helix's own notes on a message and never leave the process.
fn strip_private_fields(message: &mut Value) {
    if let Some(map) = message.as_object_mut() {
        map.retain(|key, _| !key.starts_with('_'));
    }
}

/// Some backends omit tool call ids; the conversation format needs unique ones.
fn new_call_id() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "call_{:x}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn call_id_or_new(id: Option<&str>) -> String {
    match id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => new_call_id(),
    }
}

fn tool_names(tools: &[ToolDescriptor]) -> Vec<String> {
    tools.iter().map(|t| t.name.clone()).collect()
}

impl OpenAiCompatibleAdapter {
    pub fn new(config: AppConfig) -> Self {
        let level = config.thinking_level.clone();
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            config,
            client,
            resolved_provider: tokio::sync::Mutex::new(None),
            thinking_level: std::sync::RwLock::new(level),
            context_window: AtomicUsize::new(0),
            usage: std::sync::Mutex::new(TokenUsage::default()),
            rejected_fields: std::sync::RwLock::new(Vec::new()),
        }
    }

    /// Build the full endpoint URL based on the provider's `ApiFormat`.
    fn endpoint(&self, provider_base: &str, format: &ApiFormat) -> String {
        let base = provider_base.trim_end_matches('/');
        match format {
            ApiFormat::OpenAiCompatible => {
                if base.ends_with("/chat/completions") {
                    base.to_string()
                } else {
                    format!("{}/chat/completions", base)
                }
            }
            ApiFormat::OllamaNative => {
                if base.ends_with("/api/chat") {
                    base.to_string()
                } else if base.ends_with("/api") {
                    format!("{}/chat", base)
                } else {
                    format!("{}/api/chat", base)
                }
            }
        }
    }

    /// Build the request payload, adapting field names for each format.
    fn build_payload(
        &self,
        system_prompt: &str,
        messages: &[Value],
        tools: Vec<ToolDescriptor>,
        format: &ApiFormat,
        streaming: bool,
    ) -> Value {
        match format {
            ApiFormat::OpenAiCompatible => {
                let mut msgs = vec![json!({"role": "system", "content": system_prompt})];
                for m in messages {
                    let mut modified = m.clone();
                    strip_private_fields(&mut modified);
                    if let Some(tool_calls) = modified
                        .get_mut("tool_calls")
                        .and_then(|v| v.as_array_mut())
                    {
                        for tc in tool_calls {
                            if let Some(func) = tc.get_mut("function")
                                && let Some(args) = func.get("arguments")
                                && args.is_object()
                            {
                                func["arguments"] = json!(args.to_string());
                            }
                        }
                    }
                    msgs.push(modified);
                }

                let openai_tools: Vec<Value> = tools
                    .into_iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect();

                let mut payload = json!({
                    "model":       self.config.active_model,
                    "messages":    msgs,
                    "temperature": 0.1,
                    "stream":      streaming,
                });
                // Several providers reject an empty tools array.
                if !openai_tools.is_empty() {
                    payload["tools"] = json!(openai_tools);
                }
                if streaming {
                    payload["stream_options"] = json!({ "include_usage": true });
                }

                let active_level = self.thinking_level.read().ok().and_then(|r| r.clone());
                if let Some(level) = &active_level {
                    let level_lower = level.to_lowercase();
                    if level_lower == "off" || level_lower == "disabled" {
                        // Omit reasoning_effort when explicitly disabled
                    } else if matches!(level_lower.as_str(), "low" | "medium" | "high") {
                        payload["reasoning_effort"] = json!(level_lower);
                    } else if let Ok(budget) = level.parse::<u64>() {
                        let effort = if budget == 0 {
                            None
                        } else if budget < 2048 {
                            Some("low")
                        } else if budget < 8192 {
                            Some("medium")
                        } else {
                            Some("high")
                        };
                        if let Some(e) = effort {
                            payload["reasoning_effort"] = json!(e);
                        }
                    }
                }
                if let (Ok(rejected), Some(map)) =
                    (self.rejected_fields.read(), payload.as_object_mut())
                {
                    map.retain(|key, _| !rejected.contains(&key.as_str()));
                }

                payload
            }
            ApiFormat::OllamaNative => {
                let mut msgs = vec![json!({"role": "system", "content": system_prompt})];
                for m in messages {
                    let mut modified = m.clone();
                    strip_private_fields(&mut modified);
                    if let Some(tool_calls) = modified
                        .get_mut("tool_calls")
                        .and_then(|v| v.as_array_mut())
                    {
                        for tc in tool_calls {
                            if let Some(func) = tc.get_mut("function")
                                && let Some(args_str) =
                                    func.get("arguments").and_then(|v| v.as_str())
                                && let Ok(obj) = serde_json::from_str::<Value>(args_str)
                            {
                                func["arguments"] = obj;
                            }
                        }
                    }
                    if let Some(parts) = modified.get("content").and_then(|v| v.as_array()).cloned()
                    {
                        let mut text_parts = Vec::new();
                        let mut images = Vec::new();
                        for part in parts {
                            if part.get("type").and_then(|t| t.as_str()) == Some("image_url")
                                && let Some(url) = part
                                    .get("image_url")
                                    .and_then(|iu| iu.get("url"))
                                    .and_then(|u| u.as_str())
                            {
                                let b64 = url
                                    .split_once(";base64,")
                                    .map(|(_, data)| data)
                                    .unwrap_or(url);
                                images.push(b64.to_string());
                            } else if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                                text_parts.push(text.to_string());
                            }
                        }
                        modified["content"] = json!(text_parts.join("\n"));
                        if !images.is_empty() {
                            modified["images"] = json!(images);
                        }
                    }
                    msgs.push(modified);
                }

                // Ollama native tool format mirrors OpenAI's tool schema
                let ollama_tools: Vec<Value> = tools
                    .into_iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect();

                let mut payload = json!({
                    "model":    self.config.active_model,
                    "messages": msgs,
                    "stream":   streaming,
                    "options":  { "temperature": 0.1 },
                });
                if !ollama_tools.is_empty() {
                    payload["tools"] = json!(ollama_tools);
                }
                // Without this Ollama falls back to its own small default and silently drops
                // the start of the prompt.
                let window = self.context_window.load(Ordering::Relaxed);
                if window > 0 {
                    payload["options"]["num_ctx"] = json!(window);
                }

                payload
            }
        }
    }

    /// Turn an HTTP error into something the user can act on.
    async fn explain_status(
        &self,
        provider: &Provider,
        status: reqwest::StatusCode,
        body: &str,
    ) -> anyhow::Error {
        let parsed: Value = serde_json::from_str(body).unwrap_or_default();
        let detail = parsed["error"]["message"]
            .as_str()
            .or(parsed["error"].as_str())
            .or(parsed[0]["error"]["message"].as_str())
            .unwrap_or(body)
            .trim();
        let detail = crate::tools::output::preview(detail, 500);
        let name = &provider.name;
        let model = &self.config.active_model;
        let hint = match status.as_u16() {
            401 | 403 => format!("\nCheck the API key for {name} with `helix config`."),
            404 if provider.api_format == ApiFormat::OllamaNative => {
                let url = format!("{}/api/tags", provider.base_url.trim_end_matches('/'));
                let installed: Value = match self.client.get(url).send().await {
                    Ok(resp) => resp.json().await.unwrap_or_default(),
                    Err(_) => Value::Null,
                };
                let names: Vec<&str> = installed["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m["name"].as_str())
                    .collect();
                if names.is_empty() {
                    format!("\nInstall it with `ollama pull {model}`.")
                } else {
                    format!(
                        "\nInstall it with `ollama pull {model}`, or choose an installed model with `helix config` or --model: {}",
                        names.join(", ")
                    )
                }
            }
            404 => format!(
                "\nCheck that {name} offers the model '{model}' and that its address is right (`helix config`)."
            ),
            429 => {
                "\nYou have reached a rate or spending limit. Wait a little or use another model."
                    .to_string()
            }
            _ => String::new(),
        };
        anyhow::anyhow!("{name} answered {status}: {detail}{hint}")
    }

    fn record_usage(&self, usage: TokenUsage) {
        if let Ok(mut total) = self.usage.lock() {
            total.add(usage);
        }
        let span = tracing::Span::current();
        span.record("gen_ai.usage.input_tokens", usage.input);
        span.record("gen_ai.usage.output_tokens", usage.output);
        span.record("gen_ai.usage.total_tokens", usage.input + usage.output);
    }

    /// Parse a complete (non-streaming) response from either format.
    fn parse_response(
        &self,
        resp: &Value,
        format: &ApiFormat,
        tools: &[String],
    ) -> Result<ModelResponse> {
        if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
            let msg = err["message"]
                .as_str()
                .or_else(|| err.as_str())
                .unwrap_or("unknown API error");
            anyhow::bail!("API error: {}", msg);
        }

        let message = match format {
            ApiFormat::OpenAiCompatible => &resp["choices"][0]["message"],
            ApiFormat::OllamaNative => &resp["message"],
        };

        let cut_off = match format {
            ApiFormat::OpenAiCompatible => &resp["choices"][0]["finish_reason"],
            ApiFormat::OllamaNative => &resp["done_reason"],
        } == "length";

        // ── Tool calls ────────────────────────────────────────────
        if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array())
            && !tool_calls.is_empty()
        {
            let mut calls = Vec::new();
            for tc in tool_calls {
                let func = &tc["function"];

                let args = if let Some(args_str) = func["arguments"].as_str() {
                    match serde_json::from_str::<Value>(args_str) {
                        Ok(v) => v,
                        Err(e) => {
                            return Ok(ModelResponse::ParseError {
                                raw_text: args_str.to_string(),
                                error: tool_args_error(&e, cut_off),
                            });
                        }
                    }
                } else if func["arguments"].is_object() {
                    func["arguments"].clone()
                } else {
                    json!({})
                };

                calls.push(ToolCall {
                    id: call_id_or_new(tc["id"].as_str()),
                    name: func["name"].as_str().unwrap_or("").to_string(),
                    args,
                });
            }
            if !calls.is_empty() {
                let normalized_message = match format {
                    ApiFormat::OpenAiCompatible => message.clone(),
                    ApiFormat::OllamaNative => {
                        let tool_calls_json: Vec<Value> = calls
                            .iter()
                            .map(|c| {
                                json!({
                                    "id": c.id,
                                    "type": "function",
                                    "function": { "name": c.name, "arguments": c.args.to_string() }
                                })
                            })
                            .collect();
                        json!({
                            "role": "assistant",
                            "content": message.get("content").cloned().unwrap_or(Value::Null),
                            "tool_calls": tool_calls_json
                        })
                    }
                };
                return Ok(ModelResponse::ToolCalls(calls, normalized_message));
            }
        }

        // ── Text content ──────────────────────────────────────────
        let text = message["content"].as_str().unwrap_or("").to_string();

        // Markdown fallback: extract tool call from ```json block
        if let Some(resp) = self.try_parse_markdown_tool_call(&text, tools) {
            return Ok(resp);
        }

        Ok(if cut_off {
            ModelResponse::Truncated(text)
        } else {
            ModelResponse::EndTurn(text)
        })
    }

    /// Extract a tool call from a ```json ... ``` block in model output. Only a block naming one
    /// of `tools` counts: an answer that merely shows some JSON is still an answer.
    fn try_parse_markdown_tool_call(&self, text: &str, tools: &[String]) -> Option<ModelResponse> {
        if !text.contains("```json") {
            return None;
        }
        let start = text.find("```json")? + 7;
        let end = text[start..].find("```")?;
        let json_str = &text[start..start + end];

        match serde_json::from_str::<Value>(json_str) {
            Ok(parsed) => {
                let name = parsed.get("name")?.as_str()?.to_string();
                if !tools.contains(&name) {
                    return None;
                }
                let args = parsed
                    .get("arguments")
                    .or_else(|| parsed.get("args"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let calls = vec![ToolCall {
                    id: new_call_id(),
                    name,
                    args,
                }];
                let tool_calls_json: Vec<Value> = calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.args.to_string() }
                        })
                    })
                    .collect();
                let normalized_message = json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": tool_calls_json
                });
                Some(ModelResponse::ToolCalls(calls, normalized_message))
            }
            Err(_)
                if !json_str.contains("\"arg")
                    || !tools.iter().any(|t| json_str.contains(&format!("\"{t}\""))) =>
            {
                None
            }
            Err(e) => Some(ModelResponse::ParseError {
                raw_text: text.to_string(),
                error: format!("Invalid JSON in markdown block: {}", e),
            }),
        }
    }

    fn process_stream_line(
        &self,
        line: &str,
        format: &ApiFormat,
        state: &mut StreamState,
        stream_tx: &Option<ProgressSender>,
    ) -> Result<()> {
        let json_str = if let Some(content) = line.strip_prefix("data:") {
            let content = content.trim();
            if content == "[DONE]" {
                return Ok(());
            }
            content
        } else {
            line.trim()
        };

        if json_str.is_empty() {
            return Ok(());
        }

        let parsed: Value = match serde_json::from_str(json_str) {
            Ok(v) => v,
            Err(_) => return Ok(()), // ignore malformed/non-JSON lines
        };

        // Extract error
        if let Some(err) = parsed.get("error").filter(|e| !e.is_null()) {
            let msg = err["message"]
                .as_str()
                .or_else(|| err.as_str())
                .unwrap_or("unknown API error");
            anyhow::bail!("API error in stream: {}", msg);
        }

        if let Some(usage) = TokenUsage::from_response(&parsed, format) {
            state.usage = Some(usage);
        }

        match format {
            ApiFormat::OpenAiCompatible => {
                if let Some(choices) = parsed.get("choices").and_then(|v| v.as_array())
                    && !choices.is_empty()
                {
                    let delta = &choices[0]["delta"];
                    state.cut_off |= choices[0]["finish_reason"] == "length";

                    // Reasoning/Thinking content
                    if let Some(reasoning) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .or_else(|| delta.get("thought"))
                        .and_then(|v| v.as_str())
                        && !reasoning.is_empty()
                    {
                        state.reasoning.push_str(reasoning);
                        if let Some(tx) = stream_tx {
                            let _ = tx.send(Progress::Reasoning(reasoning.to_string()));
                        }
                    }

                    // Text content
                    if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                        state.text.push_str(content);
                        if let Some(tx) = stream_tx {
                            let _ = tx.send(Progress::Text(content.to_string()));
                        }
                    }

                    // Tool calls
                    if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tool_calls {
                            let idx =
                                tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            if idx >= state.tool_calls.len() {
                                state
                                    .tool_calls
                                    .resize(idx + 1, AccumulatedToolCall::default());
                            }

                            if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                                state.tool_calls[idx].id = Some(id.to_string());
                            }
                            if let Some(sig) = tc
                                .get("thought_signature")
                                .or_else(|| tc.get("thoughtSignature"))
                                .and_then(|v| v.as_str())
                            {
                                state.tool_calls[idx].thought_signature = Some(sig.to_string());
                            }
                            if let Some(extra) = tc.get("extra_content") {
                                state.tool_calls[idx].extra_content = Some(extra.clone());
                            }
                            if let Some(func) = tc.get("function") {
                                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                                    state.tool_calls[idx].name = Some(name.to_string());
                                }
                                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                                    state.tool_calls[idx].arguments.push_str(args);
                                }
                            }
                        }
                    }
                }
            }
            ApiFormat::OllamaNative => {
                let message = &parsed["message"];
                state.cut_off |= parsed["done_reason"] == "length";
                if let Some(reasoning) = message
                    .get("reasoning_content")
                    .or_else(|| message.get("reasoning"))
                    .or_else(|| message.get("thinking"))
                    .or_else(|| message.get("thought"))
                    .and_then(|v| v.as_str())
                    && !reasoning.is_empty()
                {
                    state.reasoning.push_str(reasoning);
                    if let Some(tx) = stream_tx {
                        let _ = tx.send(Progress::Reasoning(reasoning.to_string()));
                    }
                }

                if let Some(content) = message.get("content").and_then(|v| v.as_str()) {
                    state.text.push_str(content);
                    if let Some(tx) = stream_tx {
                        let _ = tx.send(Progress::Text(content.to_string()));
                    }
                }

                if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tool_calls {
                        let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                        let args_val = &tc["function"]["arguments"];
                        let args_str = if args_val.is_string() {
                            args_val.as_str().unwrap_or("").to_string()
                        } else {
                            args_val.to_string()
                        };
                        let id = tc
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        state.tool_calls.push(AccumulatedToolCall {
                            id: Some(id),
                            name: Some(name),
                            arguments: args_str,
                            thought_signature: None,
                            extra_content: None,
                        });
                    }
                }
            }
        }

        Ok(())
    }
}

fn tool_args_error(error: &serde_json::Error, cut_off: bool) -> String {
    if cut_off {
        "The tool call was cut off by the output token limit. Make a smaller call: write long files in several steps.".to_string()
    } else {
        format!("Failed to parse tool args: {error}")
    }
}

/// Everything collected while reading a streamed response.
#[derive(Default)]
struct StreamState {
    text: String,
    reasoning: String,
    tool_calls: Vec<AccumulatedToolCall>,
    usage: Option<TokenUsage>,
    cut_off: bool,
}

#[derive(Default, Clone)]
struct AccumulatedToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    thought_signature: Option<String>,
    extra_content: Option<Value>,
}

#[async_trait]
impl ModelAdapter for OpenAiCompatibleAdapter {
    #[tracing::instrument(
        skip(self, messages, tools, stream_tx),
        fields(
            provider = %self.config.active_provider,
            model = %self.config.active_model,
            gen_ai.system = %self.config.active_provider,
            gen_ai.request.model = %self.config.active_model,
            gen_ai.usage.input_tokens = tracing::field::Empty,
            gen_ai.usage.output_tokens = tracing::field::Empty,
            gen_ai.usage.total_tokens = tracing::field::Empty,
            response_type = tracing::field::Empty,
            dataset.is_training_signal = true,
        )
    )]
    async fn call(
        &self,
        system_prompt: &str,
        messages: &[Value],
        tools: Vec<ToolDescriptor>,
        stream_tx: Option<ProgressSender>,
    ) -> Result<ModelResponse> {
        let mut cache = self.resolved_provider.lock().await;
        let provider = if let Some(ref p) = *cache {
            p.clone()
        } else {
            let p = self.config.resolve_best_provider(&self.client).await;
            *cache = Some(p.clone());
            p
        };
        // Drop the lock so it is not held during the request execution
        drop(cache);

        let format = &provider.api_format;
        let endpoint = self.endpoint(&provider.base_url, format);
        let api_key = provider.api_key.as_deref();

        let streaming = stream_tx.is_some();
        let known_tools = tool_names(&tools);
        let mut payload = self.build_payload(system_prompt, messages, tools, format, streaming);

        tracing::debug!(endpoint = %endpoint, "Calling model");

        if let Some(ref tx) = stream_tx {
            let _ = tx.send(Progress::Busy);
        }

        const MAX_HTTP_RETRIES: u32 = 3;
        let mut resp_opt: Option<reqwest::Response> = None;
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..=MAX_HTTP_RETRIES {
            let mut req = self.client.post(&endpoint).json(&payload);
            if let Some(key) = api_key {
                req = req.bearer_auth(key);
            }

            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    resp_opt = Some(resp);
                    break;
                }
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after_secs = resp
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok());
                    let body = resp.text().await.unwrap_or_default();

                    if status == reqwest::StatusCode::UNAUTHORIZED
                        && provider.name == "Ollama Cloud"
                    {
                        if let Some(ref tx) = stream_tx {
                            let _ = tx.send(Progress::Idle);
                        }
                        anyhow::bail!(
                            "Ollama Cloud authentication failed (401 Unauthorized).\n\n\
                             Please verify that:\n\
                             1. You have a valid Ollama account on https://ollama.com\n\
                             2. You have configured a valid API key for Ollama Cloud in Helix (using `/config` or via config.toml)."
                        );
                    }

                    if status == reqwest::StatusCode::BAD_REQUEST
                        && attempt < MAX_HTTP_RETRIES
                        && let Some(field) = OPTIONAL_FIELDS
                            .into_iter()
                            .find(|f| payload.get(f).is_some() && body.contains(f))
                    {
                        tracing::warn!(field, "Provider rejected an optional field; retrying");
                        if let Some(map) = payload.as_object_mut() {
                            map.remove(field);
                        }
                        if let Ok(mut rejected) = self.rejected_fields.write() {
                            rejected.push(field);
                        }
                        continue;
                    }

                    let is_transient = matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504);
                    if is_transient && attempt < MAX_HTTP_RETRIES {
                        let wait_secs = retry_after_secs.unwrap_or(1u64 << attempt).min(30);
                        tracing::warn!(
                            %status,
                            attempt = attempt + 1,
                            wait_secs,
                            "Transient HTTP error; retrying"
                        );
                        if let Some(tx) = &stream_tx {
                            let _ = tx.send(Progress::Status(format!(
                                "{} answered {}; trying again in {wait_secs}s",
                                provider.name,
                                status.as_u16()
                            )));
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
                        continue;
                    }
                    last_err = Some(self.explain_status(&provider, status, &body).await);
                    break;
                }
                Err(e) => {
                    if attempt < MAX_HTTP_RETRIES {
                        let wait_secs = 1u64 << attempt;
                        tracing::warn!(
                            error = %e,
                            attempt = attempt + 1,
                            wait_secs,
                            "Transient request error; retrying"
                        );
                        if let Some(tx) = &stream_tx {
                            let _ = tx.send(Progress::Status(format!(
                                "Cannot reach {}; trying again in {wait_secs}s",
                                provider.name
                            )));
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
                        continue;
                    }
                    last_err = Some(if e.is_connect() {
                        let hint = match provider.api_format {
                            ApiFormat::OllamaNative => "Start it with `ollama serve`",
                            _ => "Check your connection and the address in `helix config`",
                        };
                        anyhow::anyhow!(
                            "Cannot reach {} at {}. {hint}.",
                            provider.name,
                            provider.base_url
                        )
                    } else {
                        e.into()
                    });
                    break;
                }
            }
        }

        if let Some(ref tx) = stream_tx {
            let _ = tx.send(Progress::Idle);
        }

        let resp_val = match resp_opt {
            Some(r) => r,
            None => return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("API call failed"))),
        };

        if streaming {
            let mut stream = resp_val.bytes_stream();
            let mut state = StreamState::default();
            let mut line_buf = Vec::new();

            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res?;
                for &byte in chunk.iter() {
                    if byte == b'\n' {
                        let line = String::from_utf8_lossy(&line_buf).to_string();
                        line_buf.clear();
                        if !line.trim().is_empty() {
                            self.process_stream_line(&line, format, &mut state, &stream_tx)?;
                        }
                    } else {
                        line_buf.push(byte);
                    }
                }
            }
            if !line_buf.is_empty() {
                let line = String::from_utf8_lossy(&line_buf).to_string();
                if !line.trim().is_empty() {
                    self.process_stream_line(&line, format, &mut state, &stream_tx)?;
                }
            }

            if let Some(usage) = state.usage {
                self.record_usage(usage);
            }
            let StreamState {
                text: full_text,
                reasoning: full_reasoning,
                tool_calls: acc_tool_calls,
                cut_off,
                ..
            } = state;

            if !acc_tool_calls.is_empty() {
                let mut calls = Vec::new();
                let mut tool_calls_json = Vec::new();
                for atc in acc_tool_calls {
                    let name = atc.name.clone().unwrap_or_default();
                    let id = call_id_or_new(atc.id.as_deref());
                    let args_str = atc.arguments.trim();
                    let args = if args_str.is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_str::<Value>(args_str) {
                            Ok(v) => v,
                            Err(e) => {
                                return Ok(ModelResponse::ParseError {
                                    raw_text: args_str.to_string(),
                                    error: tool_args_error(&e, cut_off),
                                });
                            }
                        }
                    };
                    calls.push(ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                    });

                    let mut tc_val = json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": args.to_string() }
                    });
                    if let Some(sig) = atc.thought_signature {
                        tc_val["thought_signature"] = json!(sig);
                    }
                    if let Some(extra) = atc.extra_content {
                        tc_val["extra_content"] = extra;
                    }
                    tool_calls_json.push(tc_val);
                }

                let mut normalized_message = json!({
                    "role": "assistant",
                    "content": if full_text.is_empty() { Value::Null } else { json!(full_text) },
                    "tool_calls": tool_calls_json,
                });
                if !full_reasoning.is_empty() {
                    normalized_message["reasoning_content"] = json!(full_reasoning);
                }
                tracing::Span::current().record(
                    "response_type",
                    format!("tool_calls({})", calls.len()).as_str(),
                );
                Ok(ModelResponse::ToolCalls(calls, normalized_message))
            } else {
                if let Some(mut resp) = self.try_parse_markdown_tool_call(&full_text, &known_tools)
                {
                    if !full_reasoning.is_empty()
                        && let ModelResponse::ToolCalls(_, ref mut norm) = resp
                    {
                        norm["reasoning_content"] = json!(full_reasoning);
                    }
                    tracing::Span::current().record("response_type", "markdown_tool_call");
                    return Ok(resp);
                }
                if cut_off {
                    tracing::Span::current().record("response_type", "truncated");
                    return Ok(ModelResponse::Truncated(full_text));
                }
                tracing::Span::current().record("response_type", "end_turn");
                Ok(ModelResponse::EndTurn(full_text))
            }
        } else {
            let resp: Value = resp_val.json().await?;
            tracing::debug!(response = %resp, "Raw model response");

            let span = tracing::Span::current();
            if let Some(usage) = TokenUsage::from_response(&resp, format) {
                self.record_usage(usage);
            }

            let model_response = self.parse_response(&resp, format, &known_tools)?;
            match &model_response {
                ModelResponse::EndTurn(_) => {
                    span.record("response_type", "end_turn");
                }
                ModelResponse::ToolCalls(calls, _) => {
                    span.record(
                        "response_type",
                        format!("tool_calls({})", calls.len()).as_str(),
                    );
                }
                ModelResponse::Truncated(_) => {
                    span.record("response_type", "truncated");
                }
                ModelResponse::ParseError { .. } => {
                    span.record("response_type", "parse_error");
                }
            }

            Ok(model_response)
        }
    }

    fn provider_name(&self) -> &str {
        &self.config.active_provider
    }
    fn model_name(&self) -> &str {
        &self.config.active_model
    }
    fn set_thinking_level(&self, level: Option<String>) {
        if let Ok(mut w) = self.thinking_level.write() {
            *w = level;
        }
    }
    fn set_context_window(&self, tokens: usize) {
        self.context_window.store(tokens, Ordering::Relaxed);
    }
    fn usage(&self) -> TokenUsage {
        self.usage.lock().map(|u| *u).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_test_adapter() -> OpenAiCompatibleAdapter {
        OpenAiCompatibleAdapter::new(AppConfig::default())
    }

    #[test]
    fn test_parse_response_end_turn() {
        let adapter = make_test_adapter();
        let resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Hello, how can I help you today?"
                }
            }]
        });

        let parsed = adapter
            .parse_response(&resp, &ApiFormat::OpenAiCompatible, &[])
            .unwrap();
        match parsed {
            ModelResponse::EndTurn(text) => {
                assert_eq!(text, "Hello, how can I help you today?");
            }
            _ => panic!("Expected EndTurn response"),
        }
    }

    #[test]
    fn test_parse_response_tool_calls() {
        let adapter = make_test_adapter();
        let resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"Cargo.toml\"}"
                        }
                    }]
                }
            }]
        });

        let parsed = adapter
            .parse_response(&resp, &ApiFormat::OpenAiCompatible, &[])
            .unwrap();
        match parsed {
            ModelResponse::ToolCalls(calls, msg) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "read_file");
                assert_eq!(calls[0].id, "call_123");
                assert_eq!(calls[0].args["path"], "Cargo.toml");
                assert!(msg["tool_calls"].is_array());
            }
            _ => panic!("Expected ToolCalls response"),
        }
    }

    #[test]
    fn test_try_parse_markdown_tool_call() {
        let adapter = make_test_adapter();
        let markdown = r#"
I will inspect the project file now.
```json
{
  "name": "read_file",
  "arguments": {
    "path": "src/main.rs"
  }
}
```
"#;

        let parsed = adapter
            .try_parse_markdown_tool_call(markdown, &["read_file".to_string()])
            .expect("Should extract markdown tool call");
        match parsed {
            ModelResponse::ToolCalls(calls, _) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "read_file");
                assert_eq!(calls[0].args["path"], "src/main.rs");
            }
            _ => panic!("Expected ToolCalls response"),
        }
    }

    #[test]
    fn test_parse_response_api_error() {
        let adapter = make_test_adapter();
        let resp = json!({
            "error": {
                "message": "Quota exceeded or invalid API key",
                "type": "insufficient_quota"
            }
        });

        let result = adapter.parse_response(&resp, &ApiFormat::OpenAiCompatible, &[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Quota exceeded"));
    }

    #[test]
    fn test_stream_line_preserves_reasoning_content() {
        let adapter = make_test_adapter();
        let line = r#"data: {"choices":[{"delta":{"reasoning_content":"Step 1: Check files. "}}]}"#;
        let mut state = StreamState::default();

        adapter
            .process_stream_line(line, &ApiFormat::OpenAiCompatible, &mut state, &None)
            .expect("Should process line successfully");

        assert_eq!(state.reasoning, "Step 1: Check files. ");
        assert!(state.text.is_empty());
    }

    #[test]
    fn test_build_payload_multimodal_ollama_and_openai() {
        let adapter = make_test_adapter();
        let msgs = vec![json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "Inspect this screenshot" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ]
        })];

        let openai_payload =
            adapter.build_payload("sys", &msgs, vec![], &ApiFormat::OpenAiCompatible, false);
        assert!(openai_payload["messages"][1]["content"].is_array());
        assert_eq!(
            openai_payload["messages"][1]["content"][1]["type"],
            "image_url"
        );

        let ollama_payload =
            adapter.build_payload("sys", &msgs, vec![], &ApiFormat::OllamaNative, false);
        assert_eq!(
            ollama_payload["messages"][1]["content"],
            "Inspect this screenshot"
        );
        assert_eq!(ollama_payload["messages"][1]["images"], json!(["AAAA"]));
    }

    #[test]
    fn test_json_in_an_answer_is_not_a_tool_call() {
        let adapter = make_test_adapter();
        let tools = vec!["read_file".to_string()];
        for answer in [
            "Your manifest:\n```json\n{\"name\": \"my-app\", \"version\": \"1.0\"}\n```",
            "Example with comments:\n```json\n{ // broken\n  \"a\": 1 }\n```",
        ] {
            assert!(
                adapter
                    .try_parse_markdown_tool_call(answer, &tools)
                    .is_none()
            );
        }
        let broken = "```json\n{\"name\": \"read_file\", \"arguments\": {\"path\": }\n```";
        assert!(matches!(
            adapter.try_parse_markdown_tool_call(broken, &tools),
            Some(ModelResponse::ParseError { .. })
        ));
    }

    #[test]
    fn test_payload_hides_private_fields_and_empty_tools() {
        let adapter = make_test_adapter();
        adapter.set_context_window(8_192);
        let msgs = vec![json!({"role": "user", "content": "x", "_input": "raw"})];
        let openai = adapter.build_payload("s", &msgs, vec![], &ApiFormat::OpenAiCompatible, true);
        assert!(openai["messages"][1].get("_input").is_none());
        assert!(openai.get("tools").is_none());
        assert_eq!(openai["stream_options"]["include_usage"], true);

        let ollama = adapter.build_payload("s", &msgs, vec![], &ApiFormat::OllamaNative, true);
        assert_eq!(ollama["options"]["num_ctx"], 8_192);
        assert!(ollama["messages"][1].get("_input").is_none());
    }

    #[test]
    fn test_stream_usage_truncation_and_null_error() {
        let adapter = make_test_adapter();
        let mut state = StreamState::default();
        for line in [
            r#"data: {"error":null,"choices":[{"delta":{"content":"half"},"finish_reason":"length"}]}"#,
            r#"data:{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4}}}"#,
            "data: [DONE]",
        ] {
            adapter
                .process_stream_line(line, &ApiFormat::OpenAiCompatible, &mut state, &None)
                .unwrap();
        }
        assert!(state.cut_off && state.text == "half");
        let expected = TokenUsage {
            input: 10,
            output: 3,
            cached: 4,
        };
        assert_eq!(state.usage, Some(expected));
    }
}
