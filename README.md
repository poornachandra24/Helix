# Helix

**An open AI harness. Bring any model; Helix runs it on your machine, checks its work and keeps a record of what it did.**

A language model can only produce text. To get work done it needs something around it that gives it tools, decides what it may touch, chooses what it sees, checks the result and stops it when needed. That is a harness, and that is what Helix is. The model is the replaceable part: use a local one through Ollama or any OpenAI-compatible API, let one agent do the job or split it among several.

Helix is general-purpose, but its tools and checks are strongest for work on code.

> [!IMPORTANT]
> **Helix is an early, experimental project.** It has not had an independent security audit and is not meant for production systems. In the default `local` mode, approved commands run on your machine and can read what you can read and use the network. On Linux they can only write to the workspace, temporary directories and package caches; on macOS and Windows writes are not restricted. Use the **Docker** sandbox for work you do not trust, and see [docs/security.md](docs/security.md) for what each mode does and does not protect.

---

## What Makes It Different

Running local models, subagents, memory, MCP and tracing are common in harnesses today. Helix concentrates on one question: **how do you know the work was done properly?**

- **The harness decides what counts as checked, not the model.** Changed files are compiled or parsed after each edit. The test command is chosen before the model starts, and `cargo test | tail` or `pytest || true` does not count as a passing test. Each turn ends as `passed`, `failed`, `unverified` or `not_needed`, and Helix tells you when code was changed but not tested. The model can still edit the tests themselves, so review those changes.
- **Parallel work is merged without overwriting anything.** Subagents that edit work in their own copies of the repository. Helix merges the copies one at a time; where edits overlap, it keeps the copy and tells you where it is.
- **You can see what happened.** Sessions are plain JSONL files on your disk. Headless runs can also export the whole conversation with token usage, changed files and the verdict above as JSON, for debugging, comparing models or building datasets.
- **You can measure the harness itself.** [`evals/`](evals/README.md) contains 28 small tasks with hidden checks, to compare models, settings or versions of Helix.

### When to Choose Something Else

Other harnesses are more mature, and some do particular things better (from their documentation, January 2027):

| Tool | Consider it if you want |
|---|---|
| [Codex CLI](https://developers.openai.com/codex/agent-approvals-security) | An operating-system sandbox that also turns network access off by default |
| [Claude Code](https://code.claude.com/docs/en/sandboxing) | A sandbox on macOS as well as Linux, hooks, and a harness built for Claude models |
| [goose](https://github.com/aaif-goose/goose) | A desktop app, or a toolkit for building your own agents in Rust |
| [OpenCode](https://opencode.ai/docs/lsp) | Feedback from language servers while the model edits |
| [Aider](https://aider.chat/docs/usage/lint-test.html) | Pair programming with linting, and optionally your tests, after each edit |
| [Pi](https://github.com/earendil-works/pi) | A minimal harness that you extend yourself |

Known gaps in Helix: no desktop app or editor integration, commands can always use the network and, outside Docker, read all your files, MCP servers only as local programs, and little real-world use of swarms so far.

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

## System Architecture

```mermaid
graph TD
    You([You]) -->|request, command or message during a turn| CLI[Terminal or helix run]
    CLI --> Engine[Engine: one turn at a time]
    Memory[(Memory: SQLite + vectors)] -->|related notes| Engine
    Engine -->|finished turns| Memory
    Engine <-->|history and tools / answer or tool calls| Model[Your model: local or cloud]
    Engine -->|tool call| Policy{Permissions: deny, allow, ask}
    Policy --> Tools[Built-in and MCP tools]
    Tools -->|commands and files| Sandbox[Sandbox: local, worktree, docker, wasm]
    Tools -->|swarm| Agents[Parallel agents, each with its own engine and copy of the repository]
    Engine -->|after edits and at the end| Verify{Compiler and tests pass?}
    Verify -->|no: errors go back to the model| Engine
    Verify -->|yes| Result([Answer, changed files, /undo])
    Engine -.->|every step| Log[(Session log)]
```

---

## Permissions & Sandboxes

Three separate questions decide what the model can do:

*   **May it run?** Anything that changes something asks first, showing the command or a diff. Press `y` for once, `a` for the rest of the session or `n`; after `n` you can say what Helix should do instead. Standing rules go in `config.toml`, and deny rules always win:
    ```toml
    [permissions]
    allow = ["bash:cargo test*", "write_file:src/*"]
    deny  = ["read_file:.env", "bash:git push*"]
    ```
    Paths may be relative to the workspace, absolute or start with `~/`; a rule applies however the model writes the path.

    Without a terminal, calls that need approval are refused unless you pass `--yes`.
*   **What can it change?** On Linux (kernel 5.19 or newer), shell commands can only write to the workspace, temporary directories and package caches. Allow more in `config.toml`:
    ```toml
    [confine]
    writable = ["~/data"]   # or enabled = false
    ```
    `--allow-outside-workspace` turns this off, e.g. in a benchmark container that installs packages.
*   **What can it reach?** The sandbox mode: `local`, `worktree` (works on a copy of your repository, then merges back without overwriting files you changed meanwhile), `docker` or `wasm`. `--yes` never widens a sandbox.

`/undo` restores the files changed by the last turn (git repositories only). This includes changes you made yourself while the turn ran; Helix prints the command that shows an undone version.

---

## Key Capabilities

- **Local Memory**: Notes from earlier sessions are found by keyword (SQLite) and by meaning, with an embedding model that runs on your machine after a one-time 128 MB download. Helix needs about 60 MB of memory at the prompt and about 225 MB while the embedding model is in use (see [docs/memory_architecture.md](docs/memory_architecture.md)).
- **Project Instructions**: `AGENTS.md` (or `.agents.md`, `HELIX.md`, `CLAUDE.md`) files from the repository root down to the current directory are added to the system prompt, after your personal `AGENTS.md` in the config directory.
- **Swarm**: Helix can split a large task among parallel subagents, each with its own context window and its own copy of the repository (see [Swarm](#swarm)).
- **Verification**: After an edit the changed files are compiled or parsed, and errors go straight back to the model. Headless runs finish by running the project's tests; failures are sent back up to three times. See [Verification](#verification).
- **Prompt-Cache Friendly**: The system prompt never changes within a session. Time, memories and skills travel with the messages, and token usage (including cached tokens) is shown after each turn.
- **Tracing**: Off by default. When enabled, model calls, tool calls and a quality label per turn are sent to Pydantic Logfire through OpenTelemetry. That includes your prompts and tool output (see [docs/telemetry.md](docs/telemetry.md)).
- **Code Search & Editing**: `grep` and `glob` honour `.gitignore`; `read_file` pages through long files with line numbers; shortened command output is saved and can be read back in full.
- **Any Model**: Works with OpenAI-compatible APIs (e.g., OpenAI, OpenRouter) and Ollama. Results depend heavily on the model; small local models often struggle with long tasks. Swappable mid-session via `/use`.
- **Repair of Malformed Tool Calls**: When a tool call is not valid JSON or does not match its schema, the model gets the error and the schema and tries again.
- **Execution Modes**: Local, git worktree, Docker and WebAssembly backends behind one permission policy (see [docs/security.md](docs/security.md)).
- **Markdown Tool Parsing**: Extracts and resolves tool invocations embedded in markdown code blocks as a fallback for models lacking native tool-calling outputs.
- **Cancellation & Timeouts**: `Ctrl+C` stops the model request and kills running commands with all their child processes. Commands have a time limit (`timeout_secs`, default 300) and return partial output when they hit it.
- **Skill Registry**: Instruction files (`.md` or `.txt`) in your data directory that the model can load when a task calls for them (see [docs/skills.md](docs/skills.md)).

---

## Terminal UI Design

Helix uses a two-tone boxed conversation layout:

| Box | Color scheme | Label |
|-----|-------------|-------|
| User input | Cool blue/cyan (adaptive, `blue()` border and header) | `You` |
| Agent response | Warm amber/gold (adaptive, `yellow()` border and header, markdown formatted) | `Helix` |

Both boxes have rounded corners (`╭ ╮ ╰ ╯`) and display an `[Elapsed: X.XXs]` timer on the closing border.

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

For work with independent parts, the lead agent calls the `swarm` tool. Start one yourself with `/swarm <goal>` or `helix run --swarm "<goal>"`.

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

On Linux and macOS, `node_modules` and virtual environments are linked into each copy, and compiled Rust dependencies are shared. Other files ignored by git are missing there, except `.env`, `mcp_config.json` and `.cargo/config.toml`. Commands in a copy cannot delete or replace your own ignored files. Virtual environments with an editable install of the project are not linked, because they would run your code instead of the copy.

---

## Verification

Helix finds the test command of Rust, Go, JavaScript, Python and Make projects by itself. If a turn changes several languages, the tests of each run. Set the command if the detection is wrong; it then also runs after turns in the REPL:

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
| `--swarm` | — | Split the task among parallel subagents |
| `--no-verify` | — | Do not run the project's tests after code changes |
| `--no-memory` | `HELIX_NO_MEMORY` | Disable local ONNX semantic memory (nothing is downloaded) |
| `--no-reflection` | `HELIX_NO_REFLECTION` | Disable secondary self-reflection LLM calls |

The exit code is 1 when the run fails.

**Images**: Models that accept images can look at `.png`, `.jpg`, `.jpeg`, `.gif`, and `.webp` files via `--image <PATH>`, the `read_image` tool, and `read_file` on image paths.

---

## Model Context Protocol

Helix can use tools from MCP servers that run as local programs (`stdio`). Specify servers in `mcp_config.json` in the current directory or config directory, and Helix will spawn, initialize, and register their tool schemas on boot. A configuration that comes with a project is only used after you approve its exact contents.

See [docs/mcp_integration.md](docs/mcp_integration.md) for details.

---

## Enabling Telemetry & Tracing

Helix can send traces to [Pydantic Logfire](https://pydantic.dev/logfire), a hosted service. They contain your prompts, tool arguments and tool output. Known credential formats are masked, but source code and other secrets are not, so leave tracing off for confidential work. To turn it on:

*   **In the REPL**: Run `/telemetry on` to enable live tracing. If no write token is configured, Helix prompts you to enter it once and saves it automatically. Run `/telemetry status` to verify connectivity.
*   **Via Setup Wizard**: Run `helix config` from your shell, choose **`Configure Logfire telemetry`**, and toggle it on.
*   **Via Config File**: Set `enable_telemetry = true` and `logfire_token = "pylf_..."` in `~/.config/helix/config.toml`.
*   **Headless / CI**: Pass `--trace` (e.g. `helix run "..." --yes --trace`) or export `LOGFIRE_TOKEN="pylf_..."`.

For the recorded fields and example queries, see [docs/telemetry.md](docs/telemetry.md).

---

## Documentation

| Document | Contents |
|----------|----------|
| [docs/architecture.md](docs/architecture.md) | The engine loop, tools, verification, swarm and sandboxes |
| [docs/context_window_engineering.md](docs/context_window_engineering.md) | What the model sees, token budgets, compaction |
| [docs/memory_architecture.md](docs/memory_architecture.md) | What is remembered, how it is found, memory use |
| [docs/mcp_integration.md](docs/mcp_integration.md) | Connecting MCP servers, trust, current limits |
| [docs/installation.md](docs/installation.md) | Installation, setup wizard, Docker & config guide |
| [docs/edge_deployment.md](docs/edge_deployment.md) | Local, Docker sandbox, and Wasm deployment modes |
| [docs/ux_design.md](docs/ux_design.md) | Terminal UI system, color tokens, box math, telemetry format |
| [docs/skills.md](docs/skills.md) | Instruction files that the model loads when needed |
| [docs/telemetry.md](docs/telemetry.md) | What is traced, where it goes, and using it as training data |
| [docs/plugin_development.md](docs/plugin_development.md) | Adding tools in Rust, MCP servers and skills |
| [docs/security.md](docs/security.md) | What protects you and what does not, reporting a vulnerability |

---

## Citation

If you use Helix in your research, academic publications, or technical reports, please cite the project as follows:

```bibtex
@software{helix_2026,
  author = {Poornachandra},
  title = {Helix: An Open AI Harness in Rust},
  year = {2026},
  publisher = {GitHub},
  journal = {GitHub Repository},
  howpublished = {\url{https://github.com/poornachandra24/Helix}}
}
```
