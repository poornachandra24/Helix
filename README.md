# Helix

An open, general-purpose AI harness that you run on your own machine and can inspect.

The language model is the agent; Helix is what it runs in. You bring any model, local or hosted. Helix gives it tools, asks for your permission, contains what it does, manages its context, checks its work and records every step. Coding is what it does best today.


> [!IMPORTANT]
> **Research-Grade Prototype & Security Disclaimer**
> Helix is an experimental, research-grade AI harness and library for studying agent loops, local memory and sandboxed tool execution.
> *   **Production Notice**: This project is **not** audited or intended for production environments. 
> *   **Security Warning**: In the default `local` mode, approved commands run on your machine and can read what you can read. On Linux they can only write to the workspace, temporary directories and package caches. Use the **Docker** sandbox for work you do not trust, and see [docs/security.md](docs/security.md) for what each mode does and does not protect.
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
    Engine -->|3. Dispatch Tools| Policy[tools::policy: deny / allow / ask]
    Policy --> Tools[tools::ToolRegistry]
    Tools -->|Local / WASM / Docker| Sandbox[tools::sandbox::SandboxBackend]
    Engine -->|4. Store Turn| Memory
```

---

## Permissions & Sandboxes

Two separate questions decide what the agent can do:

*   **May it run?** Anything that changes something asks first, showing the command or a diff. Press `y` for once, `a` for the rest of the session or `n`; after `n` you can say what Helix should do instead. Standing rules go in `config.toml`, and deny rules always win:
    ```toml
    [permissions]
    allow = ["bash:cargo test*", "write_file:src/*"]
    deny  = ["read_file:.env", "bash:git push*"]
    ```
    Without a terminal, calls that need approval are refused unless you pass `--yes`.
*   **What can it change?** On Linux (kernel 5.19 or newer), shell commands can only write to the workspace, temporary directories and package caches. Allow more in `config.toml`:
    ```toml
    [confine]
    writable = ["~/data"]   # or enabled = false
    ```
    `--allow-outside-workspace` turns this off, e.g. in a benchmark container that installs packages.
*   **What can it reach?** The sandbox mode: `local`, `worktree` (works on a copy of your repository, then merges back without overwriting files you changed meanwhile), `docker` or `wasm`. `--yes` never widens a sandbox.

`/undo` restores the files changed by the last turn (git repositories only).

---

## Key Capabilities

- **Quantized Semantic Memory Index**: Combines SQLite metadata with a 4-bit TurboQuant vector index (`turbovec`) and offline ONNX `BAAI/bge-small-en-v1.5` embeddings (`fastembed`). Helix needs about 60 MB of memory at the prompt and about 225 MB while the embedding model is in use (see [docs/memory_architecture.md](docs/memory_architecture.md)).
- **Project Instructions**: `AGENTS.md` (or `.agents.md`, `HELIX.md`, `CLAUDE.md`) files from the repository root down to the current directory are added to the system prompt, after your personal `AGENTS.md` in the config directory.
- **Swarm**: The agent can split a large task among parallel subagents, each with its own context window and its own copy of the repository (see [Swarm](#swarm)).
- **Real Verification**: After an edit the changed files are compiled or parsed, and errors go straight back to the model. Headless runs finish by running the project's tests; failures are sent back up to three times. See [Verification](#verification).
- **Prompt-Cache Friendly**: The system prompt never changes within a session. Time, memories and skills travel with the messages, and token usage (including cached tokens) is shown after each turn.
- **OpenTelemetry & Fine-Tuning Tracing**: Native OpenTelemetry telemetry backed by Pydantic Logfire with call-site target filtering (>95% noise reduction) and complete trajectory metadata structured for fine-tuning small models (1B–8B) via SFT/DPO (see [docs/telemetry.md](docs/telemetry.md)).
- **Code Search & Editing**: `grep` and `glob` honour `.gitignore`; `read_file` pages through long files with line numbers; shortened command output is saved and can be read back in full.
- **API & Local Model Agnostic**: Supports any OpenAI-compatible API provider (e.g., OpenAI, OpenRouter) and native Ollama endpoints. Swappable mid-session via `/use`.
- **Schema-Guided Healer**: Detects malformed JSON tool calls, classifies errors (e.g., missing parameters or invalid tool names), and provides the target schema to the model to prompt automatic self-correction.
- **Sandboxed Execution**: Local, git worktree, Docker and WebAssembly backends behind one permission policy (see [docs/security.md](docs/security.md)).
- **Markdown Tool Parsing**: Extracts and resolves tool invocations embedded in markdown code blocks as a fallback for models lacking native tool-calling outputs.
- **Cancellation & Timeouts**: `Ctrl+C` stops the model request and kills running commands with all their child processes. Commands have a time limit (`timeout_secs`, default 300) and return partial output when they hit it.
- **Skill Registry**: Instruction files (`.md` or `.txt`) in your data directory that the model can load when a task calls for them (see [docs/skills.md](docs/skills.md)).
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
  ◆ Memory: Found N relevant workspace memories
  ▲ Code was changed but not tested
  Changed: 2 file(s) (/undo to restore)
  5120 tokens in (4096 cached), 310 out · 12s
```

While it works, Helix prints one line per tool call. A turn runs at most 20 tool steps in the REPL; headless `helix run` defaults to 30 and supports `--max-iterations 0` for no limit.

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

### Testing
```bash
cargo test                          # unit and end-to-end tests (no network or model needed)
python3 evals/run.py --model NAME   # coding tasks against a real model, see evals/README.md
```

### Running
```bash
cargo run
cargo run -- -c                     # continue the last session in this directory
cargo run -- "Fix the failing test" # one goal, then exit (same as `helix run`)
# With verbose logging
cargo run -- -v
cargo run -- -vv
```

---

## REPL Commands

| Command | Description |
|---------|-------------|
| `/help` | Show the command guide |
| `/status` | Show active model, context budget, token usage and execution mode |
| `/clear` | Reset current chat history and trigger session reflection |
| `/forget` \| `/purge` | Delete the last user/assistant turn from history, session file, and memory |
| `/swarm <goal>` | Split a large task among parallel subagents |
| `/verify` | Run the project's tests now |
| `/undo` | Restore the files changed by the last turn (git repositories only) |
| `/permissions [clear]` | Show allow/deny rules, or drop approvals given this session |
| `/config` | Reconfigure active provider / model |
| `/providers` | List configured API providers |
| `/use <name> [model]` | Hot-switch provider/model mid-session |
| `/sessions` | List previous chat sessions |
| `/resume <id>` | Load a past session into the active context |
| `/memory [query]` | Search/manage semantic memory (`--clear` to wipe) |
| `/thinking [level]` | Set or show reasoning effort (`low`, `medium`, `high`, `off`, or token budget) |
| `/ontology [cmd]` | Inspect/edit the local user & workspace ontology (`add`, `link`, `pin`, `unpin`, `forget`, `clear`) |
| `/auto [on\|off\|toggle]` | Toggle autonomous execution mode (auto-approve tool calls) in the REPL; displays `[auto]` in the prompt |
| `/mcp` | Show connected MCP servers, registered tools, and initialization status |
| `/telemetry [on\|off\|status]` | Toggle or configure Logfire OpenTelemetry tracing and token management |
| `/exit` \| `/quit` | Exit the REPL session |

**Input keys**: `Alt+Enter`, `Ctrl+J` or a trailing `\` starts a new line. `@` completes file names and `/` commands (`Tab`). `Up`/`Down` go through the history, which is kept between sessions with credentials removed. `Ctrl+C` stops the running turn; at an empty prompt, press it twice to exit.

**While Helix works** (Linux and macOS), keep typing: `Enter` sends a message that the model reads at its next step, `Esc` clears what you typed or stops the turn. Approval prompts ignore keys until you pause, so typing cannot approve anything by accident.

---

## Swarm

For work with independent parts, the agent calls the `swarm` tool. Start one yourself with `/swarm <goal>` or `helix run --swarm "<goal>"`.

*   **Context**: Every subagent has its own context window. The lead agent receives a short report from each, with the full text on disk. Subagents can pass each other notes, and a task that depends on others receives their results.
*   **Files**: Subagents that edit work in their own copy of the repository. Each copy is merged when its agent finishes. Overlapping edits are never overwritten: the copy is kept and its path reported. Without git, subagents edit the workspace one after another.
*   **Permissions**: You approve the plan once. Edits inside a copy need no further approval; `deny` rules still apply. Swarms that only read need no approval.

```toml
[swarm]
max_parallel = 4      # default 4, or 2 for a local Ollama
max_agents = 12       # subagents per swarm
max_steps = 40        # model calls per subagent
model = "small-model" # default: the active model
```

On Linux and macOS, `node_modules` and virtual environments are linked into each copy, and compiled Rust dependencies are shared. Other files ignored by git are missing there. Virtual environments with an editable install of the project are not linked, because they would run your code instead of the copy.

---

## Verification

Helix finds the test command of Rust, Go, JavaScript, Python and Make projects by itself. Set it if the detection is wrong; it then also runs after turns in the REPL:

```toml
[verify]
command = "make check"
after_edit = true     # compile or parse changed files after each edit
```

Checks that run project code (`cargo check`, `go vet`, `tsc`, tests) ask once per session. Use `--no-verify` to skip the tests at the end of a headless run.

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
| `-y`, `--yes` | `HELIX_YES`, `NON_INTERACTIVE` | Approve all tool calls (deny rules still apply; the sandbox is not widened) |
| `--allow-outside-workspace` | `HELIX_ALLOW_OUTSIDE_WORKSPACE` | Let file tools and commands write outside the current directory in `local` and `worktree` mode, e.g. in a benchmark container |
| `--trust-project-mcp` | `HELIX_TRUST_PROJECT_MCP` | Start the servers in the project's `mcp_config.json` without asking |
| `--output-trajectory <PATH>` | — | Write the conversation, token usage, step count and verification result as JSON |
| `--api-base <URL>` | `HELIX_API_BASE`, `OPENAI_BASE_URL` | Custom OpenAI-compatible Chat Completions endpoint |
| `--api-key <KEY>` | `OPENAI_API_KEY`, `OPENROUTER_API_KEY` | API key for the model endpoint |
| `-m`, `--model <ID>` | `HELIX_MODEL` | Model name to pass to the endpoint |
| `--max-iterations <N>` | `HELIX_MAX_ITERATIONS` | Max tool-loop steps (default: `30`; `0` for unlimited) |
| `--thinking <LEVEL>` | `REASONING_EFFORT`, `HELIX_THINKING_LEVEL` | Reasoning effort (`off`, `low`, `medium`, `high`, or token budget) |
| `--context-window <N>` | `HELIX_CONTEXT_WINDOW` | Override auto-detected model context window (tokens) |
| `--response-headroom <N>` | `HELIX_RESPONSE_HEADROOM` | Tokens reserved from context for reply (clamped to ≤30% of window) |
| `--image <PATH>` | — | Attach an image file (`.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`) or URL (repeatable) |
| `--swarm` | — | Ask the agent to split the task among parallel subagents |
| `--no-verify` | — | Do not run the project's tests after code changes |
| `--no-memory` | `HELIX_NO_MEMORY` | Disable local ONNX semantic memory (zero offline downloads) |
| `--no-reflection` | `HELIX_NO_REFLECTION` | Disable secondary self-reflection LLM calls |

The exit code is 1 when the run fails.

**Multimodal Support**: Helix supports visual inspection of `.png`, `.jpg`, `.jpeg`, `.gif`, and `.webp` images via `--image <PATH>`, the `read_image` tool, and `read_file` on image paths.

---

## Model Context Protocol

Helix natively supports external tool servers conforming to MCP over `stdio` transport. Specify servers in `mcp_config.json` in the current directory or config directory, and Helix will spawn, initialize, and register their tool schemas on boot. A configuration that comes with a project is only used after you approve its exact contents.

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
  title = {Helix: An Open, Inspectable AI Harness and Library in Rust},
  year = {2026},
  publisher = {GitHub},
  journal = {GitHub Repository},
  howpublished = {\url{https://github.com/poornachandra24/Helix}}
}
```
