# Helix

A high-performance, tool-calling AI agent command-line interface built in Rust.  
Designed as a research-oriented tool-calling harness, Helix provides fine-grained control over agent execution loops, dynamic context window management, session tracing, and local codebase retrieval alignment.


> [!IMPORTANT]
> **Research-Grade Prototype & Security Disclaimer**
> Helix is an experimental, research-grade AI agent harness and library designed to evaluate memory alignment mechanisms, vector quantization algorithms, and sandboxed tool execution.
> *   **Production Notice**: This project is **not** audited or intended for production environments. 
> *   **Security Warning**: Running Helix with native local tool permissions allows the LLM to execute arbitrary code on your host machine. Always use the built-in **Docker** or **WebAssembly (Wasm)** sandbox backends to isolate execution environments.
---

## System Architecture

```mermaid
graph TD
    User[User Input / REPL] -->|Prompt / Command| REPL[cli::repl::RawModeREPL]
    REPL -->|Run Turn| Engine[core::engine::Engine]
    Engine -->|1. Retrieve Context| Memory[memory::HelixMemoryEngine]
    Memory -->|Embed Query| Embed[fastembed::TextEmbedding]
    Memory -->|quantized vector search| Turbovec[turbovec::IdMapIndex]
    Memory -->|lexical keyword search| SQLite[SQLite FTS5]
    Engine -->|2. Reasoning Loop| Model[model::ModelAdapter]
    Model -->|Generate Completion| API[LLM Endpoint: OpenAI/Ollama]
    Engine -->|3. Dispatch Tools| Tools[tools::ToolRegistry]
    Tools -->|Local / WASM / Docker| Sandbox[tools::sandbox::SandboxBackend]
    Engine -->|4. Update Weights| SONA[ruvector-sona]
```

---

## Optimization & Adaptation Mechanisms

Helix implements a feedback loop to improve retrieval accuracy over time:

### Query Vector Projection Alignment (SONA)
*   **Availability**: Active in all environments.
*   **Mechanism**: On turn completion, the engine computes a trajectory quality score based on step metrics, tool errors, and healer retries. When quality is high, the SONA engine updates weights in a lightweight Low-Rank Adaptation (LoRA) projection layer to align the user's initial query vector closer to the centroid embedding of successfully retrieved workspace documents.
*   **Purpose**: Dynamically adjusts semantic memory query representations to prioritize relevant workspace files and context based on usage history.

---

## Key Capabilities

- **Quantized Semantic Memory Index**: Combines SQLite metadata with a 4-bit TurboQuant vector index (`turbovec`) and offline ONNX `BAAI/bge-small-en-v1.5` embeddings (`fastembed`). Baseline memory footprint is ~227 MiB RSS, scaling at ~3.2 MiB per 100k memories (see [docs/memory_architecture.md](docs/memory_architecture.md)).
- **In-Memory Embedding Cache**: Eliminates redundant ONNX embedding passes across retrieval and query alignment, cutting turn startup latency by ~1.5s.
- **OpenTelemetry & Fine-Tuning Tracing**: Native OpenTelemetry telemetry backed by Pydantic Logfire with call-site target filtering (>95% noise reduction) and complete trajectory metadata structured for fine-tuning small models (1B–8B) via SFT/DPO (see [docs/telemetry.md](docs/telemetry.md)).
- **Query Projection Tuning**: Applies gradient adjustments to the LoRA retrieval weights, aligning semantic searches to context that previously led to successful turns.
- **API & Local Model Agnostic**: Supports any OpenAI-compatible API provider (e.g., OpenAI, OpenRouter) and native Ollama endpoints. Swappable mid-session via `/use`.
- **Schema-Guided Healer**: Detects malformed JSON tool calls, classifies errors (e.g., missing parameters or invalid tool names), and provides the target schema to the model to prompt automatic self-correction.
- **Isolated & Secure Sandboxing**: Supports standard containers and sandboxed execution, with strict interactive confirmation prompts for local system tools.
- **Markdown Tool Parsing**: Extracts and resolves tool invocations embedded in markdown code blocks as a fallback for models lacking native tool-calling outputs.
- **Graceful Cancellation**: Uses `tokio::select!` to abort pending model requests and system tasks instantly on `Ctrl+C` without leaking background resources.
- **Active Skill Registry**: Dynamically scans, loads, and injects custom instruction files (`.md` or `.txt` containing guidelines or coding standards) from your data directory into the system prompt context, displaying loaded skills in connection banners and `/status` diagnostics (see [docs/skills.md](docs/skills.md)).
- **Terminal-Adaptive Box Layouts**: Automatically queries terminal widths to dynamically format, wrap, and pad chat logs cleanly without overflowing console boundaries.

---

## Terminal UI Design

Helix uses a two-tone boxed conversation layout:

| Box | Color scheme | Label |
|-----|-------------|-------|
| User input | Cool blue/cyan (adaptive, `blue()` border and header) | `You` |
| Agent response | Warm amber/gold (adaptive, `yellow()` border and header, markdown formatted) | `Helix` |

Both boxes use rounded Unicode rounded corners (`╭ ╮ ╰ ╯`) and display an `[Elapsed: X.XXs]` timer on the closing border.

**Post-response footnotes** (dimmed/adaptive, printed after the box closes):
```
  ◆ Memory: Found N relevant workspace memories (adapted via Micro-LoRA)
  · loop 1/20
  · [sona] quality 0.95
```

When tools are called mid-turn:
```
  ⦿ Tool: dispatching 1 → bash
  ✓ 'bash' completed (219 bytes)
```

The `· loop N/20` label shows which agent tool-use iteration is active in the interactive REPL (default max: 20; headless `helix run` defaults to 30 and supports `--max-iterations 0` for unlimited steps).

For full color token definitions and box math, see [docs/ux_design.md](docs/ux_design.md).

---

## Quick Start & Installation

Install Helix CLI on your local machine with a single setup command:

### macOS & Linux:
```bash
curl -fsSL https://raw.githubusercontent.com/poornachandra24/Helix/main/install.sh | sh
```
*(Requires **GLIBC 2.35+**, i.e. Ubuntu 22.04+, Debian 12+. If your system has an older version of C libraries, run the **Docker** image instead).*

### Windows (PowerShell):
```powershell
irm https://raw.githubusercontent.com/poornachandra24/Helix/main/install.ps1 | iex
```

### Docker (Containerized):
To run containerized without local installation:
```bash
docker run -it --rm \
  --user "$(id -u):$(id -g)" \
  -v "$(pwd)":/workspace \
  -e HELIX_HOME=/workspace/.helix \
  ghcr.io/poornachandra24/helix:latest
```

*For alternative install methods (Cargo, manual build) and configuration steps, see the dedicated [Installation & Setup Guide](docs/installation.md).*

---

## Local Development & Building

If you are developing Helix locally:

### Building
```bash
cargo build --release
```

### Running
```bash
cargo run
# With verbose logging
cargo run -- -v
cargo run -- -vv
```

---

## REPL Commands

| Command | Description |
|---------|-------------|
| `/help` | Show the command guide |
| `/status` | Show active model, context budget, SONA & optimization stats |
| `/clear` | Reset current chat history and trigger session reflection |
| `/forget` \| `/purge` | Delete the last user/assistant turn from history, session file, and memory |
| `/config` | Reconfigure active provider / model |
| `/providers` | List configured API providers |
| `/use <name> [model]` | Hot-switch provider/model mid-session |
| `/sessions` | List previous chat sessions |
| `/resume <id>` | Load a past session into the active context |
| `/memory [query]` | Search/manage semantic memory (`--clear` to wipe) |
| `/thinking [level]` | Set or show reasoning effort (`low`, `medium`, `high`, `off`, or token budget) |
| `/auto [on\|off\|toggle]` | Toggle autonomous execution mode (auto-approve tool calls) in the REPL; displays `[auto]` in the prompt |
| `/mcp` | Show connected MCP servers, registered tools, and initialization status |
| `/telemetry [on\|off\|status]` | Toggle or configure Logfire OpenTelemetry tracing and token management |
| `/optimize` | Force SONA neural adaptation & parameter consolidation |
| `/exit` \| `/quit` | Exit the REPL session |

---

## Headless & Multimodal Execution (`helix run`)

Run single tasks non-interactively in CI, scripts, or container benchmarks (e.g., Harbor / Terminal-Bench / DeepSWE):

```bash
helix run "Fix the failing tests and verify" \
  --yes \
  --api-base "$OPENAI_BASE_URL" \
  --api-key "$OPENAI_API_KEY" \
  --model "$MODEL" \
  --max-iterations 0 \
  --no-memory \
  --no-reflection
```

| Flag | Env Var Fallback | Description |
|------|------------------|-------------|
| `-y`, `--yes` | `HELIX_YES`, `NON_INTERACTIVE` | Auto-approve all tools and allow container-wide file access |
| `--api-base <URL>` | `HELIX_API_BASE`, `OPENAI_BASE_URL` | Custom OpenAI-compatible Chat Completions endpoint |
| `--api-key <KEY>` | `OPENAI_API_KEY`, `OPENROUTER_API_KEY` | API key for the model endpoint |
| `-m`, `--model <ID>` | `HELIX_MODEL` | Model name to pass to the endpoint |
| `--max-iterations <N>` | `HELIX_MAX_ITERATIONS` | Max tool-loop steps (default: `30`; `0` for unlimited) |
| `--thinking <LEVEL>` | `REASONING_EFFORT`, `HELIX_THINKING_LEVEL` | Reasoning effort (`off`, `low`, `medium`, `high`, or token budget) |
| `--context-window <N>` | `HELIX_CONTEXT_WINDOW` | Override auto-detected model context window (tokens) |
| `--response-headroom <N>` | `HELIX_RESPONSE_HEADROOM` | Tokens reserved from context for reply (clamped to ≤30% of window) |
| `--image <PATH>` | — | Attach an image file (`.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`) or URL (repeatable) |
| `--no-memory` | `HELIX_NO_MEMORY` | Disable local ONNX semantic memory (zero offline downloads) |
| `--no-reflection` | `HELIX_NO_REFLECTION` | Disable secondary self-reflection LLM calls |

**Multimodal Support**: Helix supports visual inspection of `.png`, `.jpg`, `.jpeg`, `.gif`, and `.webp` images via `--image <PATH>`, the `read_image` tool, and `read_file` on image paths.

---

## Model Context Protocol

Helix natively supports external tool servers conforming to MCP over `stdio` transport. Specify servers in `mcp_config.json` in the current directory or config directory, and Helix will spawn, initialize, and register their tool schemas on boot.

See [docs/mcp_integration.md](docs/mcp_integration.md) for details.

---

## Enabling Telemetry & Tracing

Helix includes native OpenTelemetry tracing backed by [Pydantic Logfire](https://pydantic.dev/logfire) to record agent reasoning loops, tool dispatches, and training signals:

*   **In the REPL**: Run `/telemetry on` to enable live tracing. If no write token is configured, Helix prompts you to enter it once and saves it automatically. Run `/telemetry status` to verify connectivity.
*   **Via Setup Wizard**: Run `helix config` from your shell, choose **`Configure Logfire telemetry`**, and toggle it on.
*   **Via Config File**: Set `enable_telemetry = true` and `logfire_token = "pylf_..."` in `~/.config/helix/config.toml`.
*   **Headless / CI**: Pass `--trace` (e.g. `helix run "..." --yes --trace`) or export `LOGFIRE_TOKEN="pylf_..."`.

For detailed architecture, noise reduction, and fine-tuning dataset extraction recipes, see [docs/telemetry.md](docs/telemetry.md).

---

## Documentation

| Document | Contents |
|----------|----------|
| [docs/architecture.md](docs/architecture.md) | Core engine design, self-correction strategy, orchestration loop |
| [docs/context_window_engineering.md](docs/context_window_engineering.md) | Context window as ground truth, tool injection vs registration, compaction algorithm |
| [docs/memory_architecture.md](docs/memory_architecture.md) | Procedural/episodic/long-term knowledge framework, hybrid retrieval data flow |
| [docs/mcp_integration.md](docs/mcp_integration.md) | MCP client subsystem, dynamic registration vs context injection, hot-reload |
| [docs/installation.md](docs/installation.md) | Installation, setup wizard, Docker & config guide |
| [docs/edge_deployment.md](docs/edge_deployment.md) | Local, Docker sandbox, and Wasm deployment modes |
| [docs/ux_design.md](docs/ux_design.md) | Terminal UI system, color tokens, box math, telemetry format |
| [docs/skills.md](docs/skills.md) | Custom instruction files scanning and prompt injection |
| [docs/telemetry.md](docs/telemetry.md) | OpenTelemetry pipeline, Logfire export, noise filtering, and ML fine-tuning schema |
| [docs/plugin_development.md](docs/plugin_development.md) | Writing custom Rust tools, MCP servers, and Markdown skills |
| [docs/security.md](docs/security.md) | Security architecture, CI gates, vulnerability reporting |

---

## Citation

If you use Helix in your research, academic publications, or technical reports, please cite the project as follows:

```bibtex
@software{helix_agent_2026,
  author = {Poornachandra},
  title = {Helix: A Self-Optimizing Autonomous AI Agent Harness and Library in Rust},
  year = {2026},
  publisher = {GitHub},
  journal = {GitHub Repository},
  howpublished = {\url{https://github.com/poornachandra24/Helix}}
}
```
