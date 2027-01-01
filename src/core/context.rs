use crate::tools::ToolDescriptor;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex, OnceLock};
use tiktoken_rs::{CoreBPE, cl100k_base};

static BPE: OnceLock<Option<CoreBPE>> = OnceLock::new();

fn get_bpe() -> Option<&'static CoreBPE> {
    BPE.get_or_init(|| cl100k_base().ok()).as_ref()
}

/// Token counts of texts seen before. The whole conversation is counted before every step, and
/// all but the newest messages are the same as in the step before.
static COUNTS: LazyLock<Mutex<HashMap<(u64, usize), usize>>> = LazyLock::new(Mutex::default);
const MAX_COUNTS: usize = 20_000;
/// Shorter texts are as quick to count as to look up.
const MIN_REMEMBERED: usize = 64;

fn remembered(text: &str, count: impl FnOnce() -> usize) -> usize {
    if text.len() < MIN_REMEMBERED {
        return count();
    }
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    let key = (hasher.finish(), text.len());
    let counts = || COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = counts().get(&key) {
        return *known;
    }
    let tokens = count(); // without the lock, as this can take a while
    let mut counts = counts();
    if counts.len() >= MAX_COUNTS {
        counts.clear();
    }
    counts.insert(key, tokens);
    tokens
}

// ──────────────────────────────────────────────
// Token Estimation
// ──────────────────────────────────────────────

pub struct TokenEstimator;

impl TokenEstimator {
    /// Fixed overhead per chat message (role field + JSON structural tokens).
    /// Matches cl100k_base empirical measurements (OpenAI cookbook).
    const MESSAGE_OVERHEAD: usize = 4;

    /// Estimate tokens for a text string using cl100k_base tokenizer.
    pub fn estimate_text(text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        if let Some(bpe) = get_bpe() {
            remembered(text, || bpe.encode_with_special_tokens(text).len())
        } else {
            // Heuristic fallback: count structural chars to detect code/JSON density
            let structural = text
                .chars()
                .filter(|c| matches!(c, '{' | '}' | '(' | ')' | '[' | ']' | ';' | '='))
                .count();
            let ratio = structural as f64 / text.len() as f64;

            let chars_per_token = if ratio > 0.08 {
                2.8 // code / JSON — denser than prose
            } else {
                4.0 // natural language
            };
            (text.len() as f64 / chars_per_token).ceil() as usize
        }
    }

    /// Estimate tokens for a single chat message `{"role":..., "content":..., "tool_calls":...}`.
    pub fn estimate_message(msg: &Value) -> usize {
        let mut tokens = 1 + Self::MESSAGE_OVERHEAD;

        if let Some(content) = msg.get("content") {
            if let Some(s) = content.as_str() {
                tokens += Self::estimate_text(s);
            } else if let Some(arr) = content.as_array() {
                for item in arr {
                    if item.get("type").and_then(|t| t.as_str()) == Some("image_url") {
                        // Vision models charge ~85-1600 tokens per image regardless of base64 length
                        tokens += 1024;
                    } else if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        tokens += Self::estimate_text(text);
                    } else if let Some(s) = item.as_str() {
                        tokens += Self::estimate_text(s);
                    } else {
                        tokens += Self::estimate_text(&item.to_string());
                    }
                }
            } else if !content.is_null() {
                tokens += Self::estimate_text(&content.to_string());
            }
        }

        if let Some(tool_calls) = msg.get("tool_calls").and_then(|tc| tc.as_array()) {
            for call in tool_calls {
                tokens += 8; // structural overhead for tool call envelope
                if let Some(id) = call.get("id").and_then(|id| id.as_str()) {
                    tokens += Self::estimate_text(id);
                }
                if let Some(func) = call.get("function") {
                    if let Some(name) = func.get("name").and_then(|n| n.as_str()) {
                        tokens += Self::estimate_text(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(|a| a.as_str()) {
                        tokens += Self::estimate_text(args);
                    }
                }
            }
        }

        if let Some(tool_call_id) = msg.get("tool_call_id").and_then(|id| id.as_str()) {
            tokens += Self::estimate_text(tool_call_id) + 4;
        }

        if let Some(reasoning) = msg.get("reasoning_content").and_then(|r| r.as_str()) {
            tokens += Self::estimate_text(reasoning);
        }

        tokens
    }

    /// Estimate the token cost of injecting tool schemas into every API call.
    /// Called once at tool-registration time and cached in `ContextBudget`.
    pub fn estimate_tool_descriptors(tools: &[ToolDescriptor]) -> usize {
        tools
            .iter()
            .map(|t| {
                let schema_str = t.parameters.to_string();
                Self::estimate_text(&t.name)
                    + Self::estimate_text(&t.description)
                    + Self::estimate_text(&schema_str)
                    + 12 // per-tool structural JSON overhead
            })
            .sum()
    }

    /// Estimate token cost of the system prompt (injected once per call).
    pub fn estimate_system_prompt(prompt: &str) -> usize {
        Self::estimate_text(prompt) + Self::MESSAGE_OVERHEAD
    }
}

// ──────────────────────────────────────────────
// Context Budget
// ──────────────────────────────────────────────

/// Tracks the token "accounting" for a session.
/// All non-message costs are pre-measured so the compaction logic
/// only needs to work with the message slice.
#[derive(Debug, Clone)]
pub struct ContextBudget {
    /// Total model context window size (tokens).
    pub model_window: usize,
    /// Pre-measured cost of the system prompt.
    pub system_prompt_tokens: usize,
    /// Pre-measured cost of all registered tool schemas.
    pub tool_descriptor_tokens: usize,
    /// Tokens reserved for the model's own response generation.
    pub response_headroom: usize,
}

impl ContextBudget {
    pub fn new(
        model_window: usize,
        system_prompt: &str,
        tools: &[ToolDescriptor],
        response_headroom: usize,
    ) -> Self {
        Self {
            model_window,
            system_prompt_tokens: TokenEstimator::estimate_system_prompt(system_prompt),
            tool_descriptor_tokens: TokenEstimator::estimate_tool_descriptors(tools),
            response_headroom,
        }
    }

    /// Tokens available for the conversation message history.
    pub fn available_for_messages(&self) -> usize {
        self.model_window
            .saturating_sub(self.system_prompt_tokens)
            .saturating_sub(self.tool_descriptor_tokens)
            .saturating_sub(self.response_headroom)
    }
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            model_window: 16_384,
            system_prompt_tokens: 0,
            tool_descriptor_tokens: 0,
            response_headroom: 2_048,
        }
    }
}

// ──────────────────────────────────────────────
// Context Manager
// ──────────────────────────────────────────────

/// Result of [`ContextManager::compact`].
pub struct Compaction {
    pub messages: Vec<Value>,
    pub changed: bool,
    /// Messages that were dropped, for summarising. When this is not empty, `messages[NOTE_INDEX]`
    /// is a note standing in for them.
    pub omitted: Vec<Value>,
}

/// Text the user typed for this message, or `None` if Helix or a tool produced it.
pub fn user_input(message: &Value) -> Option<&str> {
    if message["role"] != "user" || message.get("_note").is_some() {
        return None;
    }
    message["_input"].as_str().or(message["content"].as_str())
}

/// Text of a message, ignoring images.
fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Keep the first `head` and last `tail` characters of a tool output.
fn shorten(text: &str, head: usize, tail: usize) -> Option<String> {
    let total = text.chars().count();
    if total <= head + tail + 100 {
        return None;
    }
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(total - tail).collect();
    Some(format!(
        "{}\n\n... [helix: {} chars truncated to conserve context window] ...\n\n{}",
        start.trim_end(),
        total - head - tail,
        end.trim_start()
    ))
}

/// Answer any tool call left without a result, e.g. because the turn was cancelled. Providers
/// reject a conversation in which a call has no answer.
pub fn close_dangling_calls(messages: &mut Vec<Value>) {
    let mut i = 0;
    while i < messages.len() {
        let ids: Vec<String> = messages[i]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["id"].as_str().map(String::from))
            .collect();
        i += 1;
        if ids.is_empty() {
            continue;
        }
        let first = i;
        while i < messages.len() && messages[i]["role"] == "tool" {
            i += 1;
        }
        let missing: Vec<String> = ids
            .into_iter()
            .filter(|id| {
                !messages[first..i]
                    .iter()
                    .any(|m| m["tool_call_id"] == id.as_str())
            })
            .collect();
        for id in missing {
            messages.insert(
                i,
                json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": "[No result: the turn was interrupted. The call may have partly run.]"
                }),
            );
            i += 1;
        }
    }
}

/// Condensed transcript of at most about `max_chars`, giving priority to the newest messages.
pub fn transcript(messages: &[Value], per_message: usize, max_chars: usize) -> String {
    let mut lines = Vec::new();
    let mut used = 0;
    for message in messages.iter().rev() {
        let mut parts = Vec::new();
        let text = user_input(message)
            .map(str::to_string)
            .unwrap_or_else(|| text_of(message));
        if !text.trim().is_empty() {
            parts.push(shorten(&text, per_message * 2 / 3, per_message / 3).unwrap_or(text));
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let args = call["function"]["arguments"].to_string();
            parts.push(format!(
                "-> {}({})",
                call["function"]["name"].as_str().unwrap_or("?"),
                args.chars().take(per_message / 2).collect::<String>()
            ));
        }
        if parts.is_empty() {
            continue;
        }
        let line = format!(
            "{}: {}",
            message["role"].as_str().unwrap_or("?"),
            parts.join("\n")
        );
        used += line.len();
        if used > max_chars && !lines.is_empty() {
            lines.push("[earlier steps left out]".to_string());
            break;
        }
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
}

pub struct ContextManager {
    pub budget: ContextBudget,
    /// Number of leading messages to permanently pin (the user's original goal).
    keep_first_n: usize,
}

impl ContextManager {
    /// Where the compaction note is placed: right after the pinned first message.
    pub const NOTE_INDEX: usize = 1;

    pub fn new(budget: ContextBudget) -> Self {
        Self {
            budget,
            keep_first_n: 1,
        }
    }

    /// Truncate large tool outputs in older turns (older than the last keep_recent_count messages).
    /// Returns (pruned_messages, total_chars_saved).
    fn prune_historical_tool_outputs(
        &self,
        mut messages: Vec<Value>,
        keep_recent_count: usize,
    ) -> (Vec<Value>, usize) {
        let len = messages.len();
        if len <= self.keep_first_n + keep_recent_count {
            return (messages, 0);
        }

        let prune_end_idx = len.saturating_sub(keep_recent_count);
        let prune_start_idx = self.keep_first_n;
        let mut chars_saved = 0;

        for msg in messages
            .iter_mut()
            .take(prune_end_idx)
            .skip(prune_start_idx)
        {
            let is_tool = msg.get("role").and_then(|r| r.as_str()) == Some("tool");
            if !is_tool {
                continue;
            }

            if let Some(content_val) = msg.get_mut("content")
                && let Some(text) = content_val.as_str()
                && text.len() > 600
                && let Some(pruned) = shorten(text, 250, 150)
            {
                chars_saved += text.len().saturating_sub(pruned.len());
                *content_val = json!(pruned);
            }
        }

        (messages, chars_saved)
    }

    /// Enforce LLM API sequence invariants:
    /// 1. Strip leading or orphaned tool responses.
    /// 2. If an assistant message calls tools, ensure all its tool responses are retained;
    ///    otherwise discard the incomplete assistant-tool sequence as an atomic unit.
    fn repair_tool_call_invariants(messages: &mut Vec<Value>) {
        // Step 1: Strip leading orphaned tool responses
        while let Some(first) = messages.first() {
            if first.get("role").and_then(|r| r.as_str()) == Some("tool") {
                messages.remove(0);
            } else {
                break;
            }
        }

        // Step 2: Validate tool calls and tool responses
        let mut i = 0;
        let mut active_call_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        while i < messages.len() {
            let role = messages[i]
                .get("role")
                .and_then(|r| r.as_str())
                .unwrap_or("");

            if role == "assistant" {
                if let Some(tool_calls) = messages[i].get("tool_calls").and_then(|tc| tc.as_array())
                    && !tool_calls.is_empty()
                {
                    let call_ids: std::collections::HashSet<String> = tool_calls
                        .iter()
                        .filter_map(|c| c["id"].as_str().map(String::from))
                        .collect();

                    // Count how many consecutive tool responses follow and collect their IDs
                    let mut answered_ids = std::collections::HashSet::new();
                    let mut tool_count = 0;
                    for other_msg in messages.iter().skip(i + 1) {
                        if other_msg.get("role").and_then(|r| r.as_str()) == Some("tool") {
                            if let Some(id) = other_msg["tool_call_id"].as_str() {
                                answered_ids.insert(id.to_string());
                            }
                            tool_count += 1;
                        } else {
                            break;
                        }
                    }

                    // If all tool calls are answered, accept them
                    if call_ids.is_subset(&answered_ids) {
                        active_call_ids = answered_ids;
                        i += 1;
                        continue;
                    } else {
                        // Incomplete tool calls: remove assistant and any partial tool responses
                        messages.remove(i);
                        for _ in 0..tool_count {
                            if i < messages.len()
                                && messages[i].get("role").and_then(|r| r.as_str()) == Some("tool")
                            {
                                messages.remove(i);
                            }
                        }
                        continue;
                    }
                }
                active_call_ids.clear();
                i += 1;
            } else if role == "tool" {
                let id = messages[i]
                    .get("tool_call_id")
                    .and_then(|id| id.as_str())
                    .unwrap_or("");
                if active_call_ids.contains(id) {
                    i += 1;
                } else {
                    // Orphaned tool response with no active assistant caller
                    messages.remove(i);
                }
            } else {
                // user / system message
                active_call_ids.clear();
                i += 1;
            }
        }

        // Final check: strip any leading tool response that might have been left
        while let Some(first) = messages.first() {
            if first.get("role").and_then(|r| r.as_str()) == Some("tool") {
                messages.remove(0);
            } else {
                break;
            }
        }
    }

    /// Tokens a summary of omitted messages may use.
    pub fn summary_tokens(&self) -> usize {
        (self.budget.available_for_messages() / 10).clamp(20, 1_500)
    }

    /// The message that stands in for omitted ones. `request` is the user's current request if
    /// it was among them.
    pub fn omission_note(count: usize, request: Option<&str>, summary: &str) -> Value {
        let mut text = format!(
            "[Context note: {count} intermediate turns were omitted to fit the context window. The first message above is how the conversation began.]\n"
        );
        if let Some(request) = request {
            text.push_str(&format!("\nThe user's current request:\n{request}\n"));
        }
        text.push_str(&format!("\nWhat happened in the omitted part:\n{summary}"));
        json!({
            "role": "user",
            "content": text,
            "_note": true,
            "_omitted": count,
            "_request": request,
        })
    }

    /// Bring the message list within budget, counting `extra_tokens` that will be sent along
    /// with it.
    ///
    /// 1. Shorten large tool outputs in older turns.
    /// 2. If that is not enough, drop the oldest messages after the first one. A tool call and
    ///    its results stay together, and the newest exchange is always kept.
    pub fn compact(&self, messages: Vec<Value>, extra_tokens: usize) -> Compaction {
        let count =
            |msgs: &[Value]| -> usize { msgs.iter().map(TokenEstimator::estimate_message).sum() };
        let available = self
            .budget
            .available_for_messages()
            .saturating_sub(extra_tokens);
        let total = count(&messages);
        tracing::debug!(total, available, messages = messages.len(), "Context check");
        if total <= available || messages.len() <= self.keep_first_n {
            return Compaction {
                messages,
                changed: false,
                omitted: Vec::new(),
            };
        }

        let (mut messages, chars_saved) = self.prune_historical_tool_outputs(messages, 4);
        if count(&messages) <= available {
            return Compaction {
                messages,
                changed: chars_saved > 0,
                omitted: Vec::new(),
            };
        }

        // Aim below the limit so that this does not happen again on the very next step.
        let target = available * 8 / 10;
        let note_overhead = 30 + self.summary_tokens().min(available / 10);
        let mut used = count(&messages[..self.keep_first_n]) + note_overhead;
        let mut cut = messages.len();
        let mut end = messages.len();
        while end > self.keep_first_n {
            let mut start = end - 1;
            while start > self.keep_first_n && messages[start]["role"] == "tool" {
                start -= 1;
            }
            let cost = count(&messages[start..end]);
            if cut < messages.len() && used + cost > target {
                break;
            }
            used += cost;
            cut = start;
            end = start;
        }

        let mut recent = messages.split_off(cut);
        let omitted = messages.split_off(self.keep_first_n);
        Self::repair_tool_call_invariants(&mut recent);

        let mut compacted = messages;
        if !omitted.is_empty() {
            let dropped: usize = omitted
                .iter()
                .map(|m| m["_omitted"].as_u64().unwrap_or(1) as usize)
                .sum();
            // The request being worked on must survive even when its message does not.
            let request = if recent.iter().any(|m| user_input(m).is_some()) {
                None
            } else {
                omitted.iter().rev().find_map(|m| {
                    user_input(m)
                        .or(m["_request"].as_str())
                        .map(|r| shorten(r, 3_000, 1_000).unwrap_or_else(|| r.to_string()))
                })
            };
            let digest = transcript(&omitted, 200, self.summary_tokens() * 3);
            compacted.push(Self::omission_note(dropped, request.as_deref(), &digest));
            tracing::info!(dropped, "Context compacted");
        }
        let recent_start = compacted.len();
        compacted.extend(recent);

        // The newest exchange alone can be too big: shorten its tool outputs to what fits.
        let total = count(&compacted);
        if total > available {
            let tools = compacted[recent_start..]
                .iter()
                .filter(|m| m["role"] == "tool")
                .count();
            let tool_tokens: usize = compacted[recent_start..]
                .iter()
                .filter(|m| m["role"] == "tool")
                .map(TokenEstimator::estimate_message)
                .sum();
            let room = available.saturating_sub(total - tool_tokens);
            let chars = (room * 5 / 2 / tools.max(1)).max(400);
            for message in &mut compacted[recent_start..] {
                if message["role"] == "tool"
                    && let Some(short) = message["content"]
                        .as_str()
                        .and_then(|t| shorten(t, chars * 2 / 3, chars / 3))
                {
                    message["content"] = json!(short);
                }
            }
        }

        Compaction {
            messages: compacted,
            changed: true,
            omitted,
        }
    }

    /// [`Self::compact`] without a summary step, for callers that only need the result.
    pub fn compact_if_needed(&self, messages: Vec<Value>) -> (Vec<Value>, bool) {
        let result = self.compact(messages, 0);
        (result.messages, result.changed)
    }
}

impl Default for ContextManager {
    fn default() -> Self {
        Self::new(ContextBudget::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_counted_only_once() {
        let text = "a text that is long enough to be remembered by its hash and length, v1";
        assert_eq!(remembered(text, || 17), 17);
        assert_eq!(remembered(text, || unreachable!()), 17);
        assert_eq!(remembered(&text.replace("v1", "v2"), || 18), 18);
        assert_eq!(remembered("short", || 1), 1);
        assert_eq!(remembered("short", || 2), 2);
    }

    #[test]
    fn test_token_estimator_exact() {
        // "hello" = 1 token, " world" = 1 token (cl100k)
        assert_eq!(TokenEstimator::estimate_text("hello world"), 2);
        assert_eq!(TokenEstimator::estimate_text(""), 0);

        let msg = json!({
            "role": "user",
            "content": "hello world"
        });
        // 1 + 2 + 4 = 7
        assert_eq!(TokenEstimator::estimate_message(&msg), 7);
    }

    #[test]
    fn test_context_manager_compaction() {
        let budget = ContextBudget {
            model_window: 25,
            system_prompt_tokens: 0,
            tool_descriptor_tokens: 0,
            response_headroom: 5,
        };
        // Available for messages = 20 tokens.
        let manager = ContextManager::new(budget);

        // Keep first N is 1.
        let msg_goal = json!({"role": "user", "content": "goal"}); // "goal" is 1 token => total = 1+1+4 = 6 tokens
        let msg_1 = json!({"role": "assistant", "content": "reply one"}); // "reply" " one" is 2 tokens => total = 1+2+4 = 7 tokens
        let msg_2 = json!({"role": "user", "content": "reply two"}); // "reply" " two" is 2 tokens => total = 1+2+4 = 7 tokens
        let msg_3 = json!({"role": "assistant", "content": "reply three"}); // "reply" " three" is 2 tokens => total = 1+2+4 = 7 tokens
        let msg_4 = json!({"role": "user", "content": "reply four"}); // "reply" " four" is 2 tokens => total = 1+2+4 = 7 tokens

        // Total for [goal, msg_1, msg_2, msg_3, msg_4] = 6 + 7 + 7 + 7 + 7 = 34 tokens (> 20 available)
        let messages = vec![
            msg_goal.clone(),
            msg_1.clone(),
            msg_2.clone(),
            msg_3.clone(),
            msg_4.clone(),
        ];
        let (compacted, was_compacted) = manager.compact_if_needed(messages);

        assert!(was_compacted);
        // Should keep the first (goal) and the last (msg_4), plus a system notice message
        assert_eq!(compacted.len(), 3);
        assert_eq!(compacted[0]["content"], "goal");
        assert!(
            compacted[1]["content"]
                .as_str()
                .unwrap()
                .contains("omitted")
        );
        assert_eq!(compacted[2]["content"], "reply four");
    }

    #[test]
    fn test_token_estimator_tool_calls_and_responses() {
        let msg_with_tools = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [
                {
                    "id": "call_abc123",
                    "type": "function",
                    "function": {
                        "name": "str_replace",
                        "arguments": "{\"path\":\"src/main.rs\",\"old_str\":\"foo\",\"new_str\":\"bar\"}"
                    }
                }
            ]
        });
        let tokens = TokenEstimator::estimate_message(&msg_with_tools);
        // Previously this was estimated as 5 tokens. Now it measures the full tool call payload (> 20 tokens).
        assert!(tokens > 20);

        let tool_resp = json!({
            "role": "tool",
            "tool_call_id": "call_abc123",
            "content": "successfully replaced"
        });
        let resp_tokens = TokenEstimator::estimate_message(&tool_resp);
        assert!(resp_tokens >= 8);
    }

    #[test]
    fn test_stage1_tool_output_pruning() {
        // Build a history where an older tool response has a massive output (~2000 chars)
        let large_tool_output = "error log failure trace dump line item\n".repeat(50);
        let budget = ContextBudget {
            model_window: 180,
            system_prompt_tokens: 0,
            tool_descriptor_tokens: 0,
            response_headroom: 10,
        };
        // Available tokens = 170
        let manager = ContextManager::new(budget);

        let messages = vec![
            json!({"role": "user", "content": "goal"}),
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "c1",
                "content": large_tool_output
            }),
            json!({"role": "user", "content": "next step"}),
            json!({"role": "assistant", "content": "working"}),
            json!({"role": "user", "content": "status"}),
            json!({"role": "assistant", "content": "done"}),
        ];

        let (compacted, was_compacted) = manager.compact_if_needed(messages);
        assert!(was_compacted);

        // Stage 1 should have pruned the large tool output (index 2) without dropping any messages
        assert_eq!(compacted.len(), 7);
        let tool_msg = &compacted[2];
        assert_eq!(tool_msg["role"], "tool");
        let content = tool_msg["content"].as_str().unwrap();
        assert!(content.contains("[helix:"));
        assert!(content.contains("chars truncated to conserve context window"));
    }

    #[test]
    fn test_repair_tool_call_invariants_removes_orphans() {
        let mut messages = vec![
            // Orphaned tool response at the start
            json!({"role": "tool", "tool_call_id": "orphan1", "content": "result"}),
            // Valid assistant + tool
            json!({
                "role": "assistant",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
            // Broken assistant with missing tool response
            json!({
                "role": "assistant",
                "tool_calls": [{"id": "c2", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]
            }),
            json!({"role": "user", "content": "hello"}),
        ];

        ContextManager::repair_tool_call_invariants(&mut messages);

        // Orphaned tool response at index 0 should be gone.
        // Broken assistant with call "c2" (which had no tool response) should be gone.
        // Remaining should be the valid pair and user message.
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "user");
    }

    #[test]
    fn test_stage2_turn_omission_with_hysteresis() {
        let budget = ContextBudget {
            model_window: 40,
            system_prompt_tokens: 0,
            tool_descriptor_tokens: 0,
            response_headroom: 5,
        };
        // Available tokens = 35. Target budget with 80% hysteresis = 28 tokens.
        let manager = ContextManager::new(budget);

        let messages = vec![
            json!({"role": "user", "content": "goal"}),
            json!({"role": "assistant", "content": "step 1"}),
            json!({"role": "user", "content": "step 2"}),
            json!({"role": "assistant", "content": "step 3"}),
            json!({"role": "user", "content": "step 4"}),
            json!({"role": "assistant", "content": "step 5"}),
        ];

        let (compacted, was_compacted) = manager.compact_if_needed(messages);
        assert!(was_compacted);

        // First message is goal
        assert_eq!(compacted[0]["content"], "goal");
        // Intermediate system note
        assert!(
            compacted[1]["content"]
                .as_str()
                .unwrap()
                .contains("intermediate turns were omitted")
        );
        // Final message is preserved
        assert_eq!(compacted.last().unwrap()["content"], "step 5");
    }

    #[test]
    fn test_token_estimator_image_url() {
        let huge_b64 = "A".repeat(100_000);
        let msg = json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "describe" },
                { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{}", huge_b64) } }
            ]
        });
        let est = TokenEstimator::estimate_message(&msg);
        assert!(
            est < 2000,
            "Image token estimate should not count raw base64 bytes, got {}",
            est
        );
        assert!(est >= 1024);
    }

    #[test]
    fn test_compaction_keeps_request_and_latest_results() {
        let manager = ContextManager::new(ContextBudget {
            model_window: 2_000,
            system_prompt_tokens: 0,
            tool_descriptor_tokens: 0,
            response_headroom: 500,
        });
        let call = |id: &str| {
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": id, "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
            ]})
        };
        let result =
            |id: &str, text: String| json!({"role": "tool", "tool_call_id": id, "content": text});
        let mut messages = vec![
            json!({"role": "user", "content": "old goal", "_input": "old goal"}),
            json!({"role": "assistant", "content": "done"}),
            json!({"role": "user", "content": "ctx fix parser", "_input": "fix the parser"}),
        ];
        for i in 0..20 {
            messages.push(call(&format!("c{i}")));
            messages.push(result(&format!("c{i}"), format!("step {i} ").repeat(60)));
        }
        messages.push(call("last"));
        messages.push(result(
            "last",
            format!("BEGIN {} END", "word ".repeat(9_000)),
        ));

        let out = manager.compact(messages, 100);
        let total: usize = out
            .messages
            .iter()
            .map(TokenEstimator::estimate_message)
            .sum();
        assert!(total <= 1_400, "still {total} tokens");
        assert!(!out.omitted.is_empty());
        let note = out.messages[ContextManager::NOTE_INDEX].clone();
        assert_eq!(note["role"], "user");
        assert!(note["content"].as_str().unwrap().contains("fix the parser"));
        assert!(user_input(&note).is_none());
        let last = out.messages.last().unwrap()["content"].as_str().unwrap();
        assert!(last.starts_with("BEGIN") && last.ends_with("END"));

        // Compacting again carries the request and the running count forward.
        let mut again = out.messages;
        for i in 0..20 {
            again.push(call(&format!("d{i}")));
            again.push(result(&format!("d{i}"), format!("more {i} ").repeat(60)));
        }
        let second = manager.compact(again, 100);
        let note2 = &second.messages[ContextManager::NOTE_INDEX];
        assert!(
            note2["content"]
                .as_str()
                .unwrap()
                .contains("fix the parser")
        );
        assert!(note2["_omitted"].as_u64() > note["_omitted"].as_u64());
    }

    #[test]
    fn test_close_dangling_calls() {
        let mut messages = vec![
            json!({"role": "assistant", "tool_calls": [{"id": "a"}, {"id": "b"}]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "ok"}),
            json!({"role": "user", "content": "next"}),
            json!({"role": "assistant", "tool_calls": [{"id": "c"}]}),
        ];
        close_dangling_calls(&mut messages);
        let ids: Vec<_> = messages
            .iter()
            .filter_map(|m| m["tool_call_id"].as_str())
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(messages[3]["content"], "next");
    }
}
