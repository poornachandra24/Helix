# Context Window Engineering & Management

In Helix, the **Context Window is the ultimate ground truth**. Regardless of the complexity of vector databases, lexical search indices, local file systems, or external MCP servers, the intelligence and accuracy of the model are entirely dictated by the exact contents of the LLM context window at the moment of the API call. 

Harnessing this requires rigorous context engineering: optimizing token budgets, dynamically registering tools, and compacting conversation histories to maximize reasoning quality while preventing budget overflow.

---

## 1. Tool Registration vs. Context Window Presence

A key distinction in Helix's architecture is the difference between tool registration and its active presence in the context window:

*   **Tool Registration**: When Helix starts or hot-reloads `mcp_config.json`, the native tools and external MCP tools are discovered, parsed, and loaded into the memory-bound `ToolRegistry`. At this stage, the tools are *registered* but do not yet consume any LLM token budget. They are passively available for execution.
*   **Context Window Presence**: During a reasoning step, Helix serializes the active tools from the registry into JSON Schema definitions (OpenAI tool call format) and injects them into the `tools` array of the Chat Completion request. Once serialized, they are *within the context window*. Because every tool schema consumes valuable token budget, Helix only injects tools that are registered and allowed, preventing unnecessary context bloat.

---

## 2. Context Window Allocation

The context window is segmented into distinct allocations to balance instructions, schemas, history, and generation headroom:

```
+-----------------------------------------------------------+
| System Prompt (Grounding & Core Instructions)             |
+-----------------------------------------------------------+
| Active Tool Schemas (Serialized JSON from ToolRegistry)   |
+-----------------------------------------------------------+
| First User Message (How the conversation began)           |
+-----------------------------------------------------------+
| Compaction Note (Summary of omitted messages, if any)     |
+-----------------------------------------------------------+
| Recent History (Verbatim, with per-turn context)          |
+-----------------------------------------------------------+
| Loaded Skills (Sent with each call, not stored)           |
+-----------------------------------------------------------+
| Response Headroom (Reserved output token budget)          |
+-----------------------------------------------------------+
```

The system prompt and tool schemas come first and stay identical between calls, so providers can reuse their prompt cache. Everything that varies (current time, retrieved memories, project facts) is appended to the user message in a `<helix-context>` block. Token usage reported by the provider, including cached tokens, is shown after each turn and in `/status`.

For a local Ollama server Helix sends its window as `num_ctx`; otherwise Ollama would silently cut the prompt to its own default. Because Ollama reserves memory for the whole window, it is limited to 16,384 tokens unless you set `context_window_override` or `--context-window`.

---

## 3. Dynamic Context Compaction & Management

To prevent payload overflows (`400 Bad Request`) while preserving critical long-term context, `src/core/context.rs` executes a continuous context compaction cycle:

```mermaid
graph TD
    A[Before each model call] --> B[Estimate total tokens]
    B --> C{Fits the budget?}
    C -- Yes --> D[Send request]
    C -- No --> E[Shorten large tool outputs in older messages]
    E --> F{Fits now?}
    F -- Yes --> D
    F -- No --> G[Drop the oldest messages after the first one]
    G --> H[Ask the model to summarize them]
    H --> I[Insert the summary as a note]
    I --> D
```

### 3.1 Token Estimation
Helix uses `tiktoken-rs` to count the exact token consumption of:
1.  The base system prompt.
2.  All serialized tool schemas.
3.  The active conversation history (system messages, user inputs, assistant outputs, tool results).

### 3.2 Response Headroom
To ensure the LLM has sufficient output generation slots to complete its chain-of-thought planning and tool calls, Helix reserves a dedicated block of tokens (typically 4,096 tokens) as **Response Headroom**. The active context window size is calculated as:
$$\text{Active Context Window} = \text{Max Model Tokens} - \text{Response Headroom}$$

### 3.3 The Compaction Algorithm
When the history exceeds the available budget:
1.  **Shorten**: Tool outputs over 600 characters, except in the last four messages, keep only their start and end. If that is enough, nothing is dropped.
2.  **Drop**: The oldest messages after the first one are removed until the rest fits in 80% of the budget, so that this does not repeat on the next step. A tool call and its results always stay together, and the newest exchange is always kept.
3.  **Summarize**: The dropped messages are summarized by the active model. If that call fails, a mechanical digest (requests, tool calls, start and end of outputs) is used instead. If the current request was among them, it is quoted in the note.
4.  **Last resort**: If the newest tool outputs alone are too big, they are shortened to fit.
