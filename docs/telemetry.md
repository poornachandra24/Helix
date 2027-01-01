# Tracing

Helix can send OpenTelemetry traces to [Pydantic Logfire](https://pydantic.dev/logfire), a hosted service.

> [!WARNING]
> Tracing is off by default. When it is on, your prompts, the answers, tool arguments and tool output (up to 2,048 characters per call) leave your machine. Known credential formats are masked. Source code and personal data are not. Leave it off for confidential work.

To keep a record on your machine instead, use `helix run --output-trajectory FILE`.

## Turning it on

You need a write token from your Logfire project settings.

- **In Helix**: `/telemetry on` asks for the token and saves it.
- **Setup**: run `helix config` and choose `Configure Logfire telemetry`.
- **Configuration file**:
  ```toml
  enable_telemetry = true
  logfire_token = "pylf_v1_us_..."
  ```
- **For one run**: set `LOGFIRE_TOKEN` and pass `--trace`, for example `helix run "..." --yes --trace`.

| Command | Description |
|---|---|
| `/telemetry status` | Show whether tracing is on, and where traces go |
| `/telemetry on` | Turn tracing on |
| `/telemetry off` | Turn tracing off and keep the token |
| `/telemetry token <token>` | Save another token |

## Recorded fields

### `run_turn`: one turn
- `session_id`: ID of the chat (`YYYYMMDD_HHMMSS_<process id>`).
- `turn`: Number of the turn, starting at 0.
- `input`: Your request.
- `output`: The answer.
- `model` & `provider`: The model and provider used.
- `dataset.is_training_signal`: Always `true`, for filtering.
- `dataset.quality_tier`: `high`, `medium` or `low`:
  - `high`: Score of 0.8 or more: few steps, no repaired calls, code changes tested.
  - `medium`: Score from 0.5 to 0.8. Untested code changes are never rated higher.
  - `low`: The turn failed, the last check after a code change failed, or the score is below 0.5.
- `dataset.tools_used`: Comma-separated list of unique tools called (e.g. `"read_file,bash"`).
- `dataset.has_healer_retries`: Whether a malformed tool call had to be repaired.
- `dataset.healer_retry_count`: Number of repair attempts.
- `turn_quality`: The score behind the tier, from 0 to 1.
- `dataset.verification`: `not_needed`, `unverified`, `passed` or `failed`.

### `tool_call`: one tool call
- `tool.name`: Name of the executed tool (e.g. `read_file`, `bash`, `web_search`).
- `tool.id`: Correlation ID of the tool call.
- `tool.args`: The arguments as JSON.
- `tool.output`: The output, shortened to 2,048 characters.
- `tool.error`: The error, if the call failed.
- `tool.success`: Whether the call succeeded.
- `dataset.is_training_signal`: Always `true`, for filtering.

### `call`: one model call
- `gen_ai.system`: Provider identifier (e.g. `Custom (OpenAI-compatible)`, `Ollama`).
- `gen_ai.request.model`: Target model name.
- `gen_ai.usage.input_tokens`: Prompt token count.
- `gen_ai.usage.output_tokens`: Completion token count.
- `gen_ai.usage.total_tokens`: Total token count.
- `response_type`: Type of model response (`tool_calls(N)`, `end_turn`, `markdown_tool_call`).
- `dataset.is_training_signal`: Always `true`, for filtering.

The quality tier comes from simple rules and does not say whether an answer was correct.

## Queries

Logfire can be queried with SQL. This lists the turns with a high tier:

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

## Using traces as training data

- Check the terms of your model provider before you train on its output.
- Traces do not contain preference pairs. For DPO, run the same task several times and pair the results yourself.
- Long outputs are shortened. `--output-trajectory` saves the full conversation.

## Implementation

Spans go through a channel to a background task that sends them in batches, so turns do not wait for the network (`src/core/telemetry.rs`). The region is read from the token. `helix run` sends the remaining spans before it exits.

Spans from HTTP and tokenizer libraries are left out. Setting `RUST_LOG` replaces this filter.
