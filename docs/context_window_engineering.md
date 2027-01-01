# Context window

This page describes what Helix sends to the model and what it does when the context window is full.

## What is sent

```
+--------------------------------------------+
| System prompt                              |
+--------------------------------------------+
| Tool descriptions                          |
+--------------------------------------------+
| First user message                         |
+--------------------------------------------+
| Summary of removed messages, if any        |
+--------------------------------------------+
| Recent messages                            |
+--------------------------------------------+
| Loaded skills                              |
+--------------------------------------------+
| Space reserved for the reply               |
+--------------------------------------------+
```

The system prompt and tool descriptions stay the same between calls, so providers can cache them. The time, notes from memory and project facts are added to the user message in a `<helix-context>` block.

Every tool description uses tokens, including those of MCP servers. Connect only the servers you need.

## Window size

Helix gets the window size from, in this order: `--context-window` or `context_window_override`, its list of known models, the model name, the provider, and OpenRouter's model list.

Ollama reserves memory for the whole window, so Helix requests at most 16,384 tokens from a local Ollama unless you set a size yourself.

## Space for the reply

Helix reserves between 512 and 16,384 tokens for the reply, depending on the window and the reasoning level, and never more than 30% of the window. Set `response_headroom` to choose the number.

## When the window is full

Helix checks the size before every model call (`src/core/context.rs`):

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

1. **Shorten.** Tool outputs over 600 characters keep only their start and end, except in the last four messages.
2. **Remove.** If that is not enough, the oldest messages after the first one are removed until the rest fits in 80% of the budget. Tool calls stay together with their results.
3. **Summarize.** The model summarizes the removed messages. If that fails, Helix inserts a list of the requests, tool calls and shortened outputs. If the current request was removed, it is quoted.
4. **Last resort.** If the newest tool outputs are still too large, they are shortened.

Tokens are counted with OpenAI's `cl100k` tokenizer, so counts for other models are approximate.
