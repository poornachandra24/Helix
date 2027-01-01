# Tracing

Helix can send OpenTelemetry traces of its work to [Pydantic Logfire](https://pydantic.dev/logfire), a hosted service. Use them to see what happened in a turn, compare models, or collect examples for training.

> [!WARNING]
> Tracing is **off by default**. When it is on, your prompts, the model's answers, tool arguments and tool output (up to 2,048 characters per call) leave your machine. Known credential formats, such as API keys and `PASSWORD=...`, are masked first. Source code, personal data and unknown kinds of secrets are not. Leave tracing off for confidential work.

For a record that stays on your machine, use the session files in Helix's state directory (masked the same way) or `helix run --output-trajectory FILE`.

---

## Turning It On

There are four ways to turn tracing on:

### Method 1: From the Interactive REPL (Recommended)
While inside a Helix chat session, manage telemetry live:
```text
/telemetry on
```
* If a Logfire write token is already saved, telemetry activates immediately.
* If no token is found, Helix prompts: `Enter your Logfire token: ` and saves it to your config file automatically.
* Verify your connection status at any time with:
```text
/telemetry status
```

### Method 2: Interactive Setup Wizard (`helix config`)
Run the configuration wizard from your terminal:
```bash
helix config
```
1. Select option **`Configure Logfire telemetry`**.
2. Choose **`Toggle telemetry (currently: Disabled)`**.
3. When prompted, enter your Logfire write token (obtained from your Logfire dashboard under **Project Settings -> Write Tokens**).
4. The wizard verifies and persists your token and enables telemetry across all future sessions.

### Method 3: Persistent Config File (`config.toml`)
Add the following fields directly to your configuration file (located at `~/.config/helix/config.toml` on Linux, `~/Library/Preferences/com.helix.helix/config.toml` on macOS):
```toml
enable_telemetry = true
logfire_token = "pylf_v1_us_your_write_token_here"
```

### Method 4: Environment Variable & Headless Runs
For headless runs, CI pipelines, or benchmark evaluations, pass your token via environment variable without saving it to disk:
```bash
export LOGFIRE_TOKEN="pylf_v1_us_your_write_token_here"
```
Or enable tracing per command with the `--trace` CLI flag:
```bash
# Headless run with tracing enabled
helix run "Explain the architecture of this repo" --yes --trace

# Interactive REPL with tracing forced on
helix --trace
```

---

## 1. Subsystem Architecture

Spans go through a channel to a background task, so turns do not wait for the network:

```mermaid
graph TD
    subgraph Tracing Subscriber Layer
        Turn[core::engine::run_turn] -->|Span: run_turn| OTelLayer[tracing_opentelemetry::layer]
        Step[core::engine::Agent step] -->|Span: Agent step| OTelLayer
        Tools[core::engine::dispatch_tools] -->|Span: tool_call| OTelLayer
        Model[model::ModelAdapter::call] -->|Span: call| OTelLayer
    end

    subgraph Target Noise Filter
        OTelLayer -->|Call-site EnvFilter| Filter{Filter Match?}
        Filter -->|tokenizers, hyper, reqwest, h2, mio| Drop[Dropped]
        Filter -->|helix=info| Processor[core::telemetry::DynamicSpanProcessor]
    end

    subgraph Background Export Pipeline
        Processor -->|mpsc::unbounded_channel Box SpanData| ExporterTask[Tokio Exporter Task]
        ExporterTask -->|Batch 64 spans or 500ms tick| LogfireExporter[logfire::span_exporter]
        LogfireExporter -->|HTTP POST OTLP/JSON| LogfireCloud[Logfire API Endpoint]
    end

    subgraph Graceful Flush & Shutdown
        CLI[cli::run / cli::repl::exit_gracefully] -->|Flush / Shutdown oneshot| ExporterTask
        ExporterTask -->|Drain queue & flush HTTP| CLI
    end
```

### Key Architectural Characteristics
1. **Dynamic Toggling**: Telemetry can be enabled, disabled, or configured with an API token at runtime without a restart.
2. **Channel Decoupling**: Tracing spans are boxed (`Box<SpanData>`) and dispatched over an asynchronous Tokio unbounded channel (`mpsc::unbounded_channel`). Model calls and the terminal do not wait for it.
3. **Synchronized Flush & Shutdown**: Short-lived commands (e.g. `helix run "..." --trace`) use `telemetry.flush().await` and `telemetry.shutdown().await` with `tokio::sync::oneshot` channels to send the remaining spans before the process ends.
4. **Endpoint Resolution**: Automatically detects and routes telemetry to regional endpoints (US, EU, Staging) by parsing the embedded token prefix (e.g., `pylf_v1_us_...` vs `pylf_v1_eu_...`).

---

## 2. Filtering

HTTP clients, async I/O and tokenizers create many small spans that say nothing about the agent's work. In one trace from early development they were about 145 of 150 spans. Helix leaves them out, so a simple turn consists of a handful of spans: the turn, its steps, model calls and tool calls.

### Call-Site Filter Implementation
In `src/core/telemetry.rs`, the OpenTelemetry layer is wrapped with an explicit `EnvFilter` applied at the subscriber level:

```rust
let otel_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
    EnvFilter::new(
        "helix=info,tokenizers=off,hyper=off,hyper_util=off,reqwest=off,h2=off,mio=off,want=off,fastembed=warn",
    )
});
let otel_layer = tracing_opentelemetry::layer()
    .with_tracer(otel_tracer)
    .with_filter(otel_filter);
```

Setting `RUST_LOG` replaces this filter.

---

## 3. Recorded Fields

The fields are meant to make it easy to find useful examples, for instance to fine-tune a small model. Know the limits before you do:

*   The quality label comes from simple rules (repaired tool calls, compaction, number of steps, verification). It does not say whether an answer was correct.
*   Traces do not contain preference pairs. For DPO you need a better and a worse answer to the same prompt, for example by running the same tasks several times and pairing the results yourself.
*   Long outputs are shortened. `--output-trajectory` has the full conversation.
*   Check the terms of the model provider before training on its output.

### Span Attributes

#### 1. `run_turn` (Root Conversation Turn)
* `session_id`: Unique identifier for the chat session (`YYYYMMDD_HHMMSS_<process id>`).
* `turn`: Zero-indexed integer turn number within the session.
* `input`: The exact user query or instruction.
* `output`: The final assistant text response.
* `model` & `provider`: The LLM used to execute the turn.
* `dataset.is_training_signal`: Boolean (`true`) for filtering queries.
* `dataset.quality_tier`: Categorical rating (`"high"` | `"medium"` | `"low"`):
  - `"high"`: Turn quality $\ge 0.8$ (few steps, no healer retries, code changes verified).
  - `"medium"`: Quality $0.5 \le q < 0.8$. Unverified code changes are never rated higher.
  - `"low"`: The turn failed, the last check after a code change failed, or $q < 0.5$.
* `dataset.tools_used`: Comma-separated list of unique tools called (e.g. `"read_file,bash"`).
* `dataset.has_healer_retries`: Whether a malformed tool call had to be repaired.
* `dataset.healer_retry_count`: Number of repair attempts.
* `turn_quality`: The heuristic score behind the tier (0.0 to 1.0).
* `dataset.verification`: `not_needed`, `unverified`, `passed` or `failed`.

#### 2. `tool_call` (Environment Action & Observation)
* `tool.name`: Name of the executed tool (e.g. `read_file`, `bash`, `web_search`).
* `tool.id`: Correlation ID of the tool call.
* `tool.args`: Complete JSON arguments supplied by the model.
* `tool.output`: Execution output/observation returned by the sandbox (shortened to 2,048 characters).
* `tool.error`: Detailed error message if the tool failed.
* `tool.success`: Boolean indicating whether the tool completed without errors.
* `dataset.is_training_signal`: Boolean (`true`).

#### 3. `call` (Model Generation Step)
* `gen_ai.system`: Provider identifier (e.g. `Custom (OpenAI-compatible)`, `Ollama`).
* `gen_ai.request.model`: Target model name.
* `gen_ai.usage.input_tokens`: Prompt token count.
* `gen_ai.usage.output_tokens`: Completion token count.
* `gen_ai.usage.total_tokens`: Total token count.
* `response_type`: Type of model response (`tool_calls(N)`, `end_turn`, `markdown_tool_call`).
* `dataset.is_training_signal`: Boolean (`true`).

---

## 4. Querying the Traces

Logfire can be queried with SQL, in its web interface or through its own MCP server. Helix itself cannot connect to that server yet, because it only supports MCP servers that run as local programs.

### Example 1: Turns with a high label

```sql
SELECT
    attributes->>'session_id' as session_id,
    attributes->>'turn' as turn,
    attributes->>'input' as prompt,
    attributes->>'output' as response,
    attributes->>'dataset.tools_used' as tools_used,
    duration as turn_latency_s
FROM records
WHERE span_name = 'run_turn'
  AND attributes->>'dataset.is_training_signal' = 'true'
  AND attributes->>'dataset.quality_tier' = 'high'
ORDER BY start_timestamp DESC;
```

### Example 2: Turns with a high or low label
These are single turns, not pairs for the same prompt:

```sql
SELECT
    attributes->>'input' as prompt,
    attributes->>'output' as completion,
    attributes->>'dataset.quality_tier' as quality_tier,
    attributes->>'turn_quality' as turn_quality,
    attributes->>'dataset.healer_retry_count' as retries
FROM records
WHERE span_name = 'run_turn'
  AND attributes->>'dataset.is_training_signal' = 'true'
  AND attributes->>'dataset.quality_tier' IN ('high', 'low')
ORDER BY start_timestamp DESC;
```

---

## 5. CLI Commands & Configuration

### REPL Telemetry Commands
Manage telemetry directly from the interactive REPL:

```text
/telemetry status           - Display current telemetry status, endpoint, and token preview
/telemetry on               - Enable Logfire telemetry (prompts for write token if not set)
/telemetry off              - Disable telemetry (preserves saved token in config)
/telemetry token <token>    - Update and persist a new Logfire write token
```

### Persistent Configuration (`~/.config/helix/config.toml`)
Telemetry settings persist across sessions in the user configuration file:

```toml
enable_telemetry = true
logfire_token = "pylf_v1_us_your_write_token_here"
```

### Environment Variables
* `LOGFIRE_TOKEN`: Set the Logfire write token via environment variable without writing to disk.
* `RUST_LOG`: Override default logging levels (e.g., `RUST_LOG=helix=debug`).

### Headless CLI Flag
Capture traces during automated test runs or CI benchmark tasks:

```bash
helix run "Check the version in Cargo.toml and tell me" --yes --trace
```
