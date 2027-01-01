# Helix

Helix is an open-source AI harness written in Rust. It connects a language model to your files and terminal, asks before it changes anything, and runs your project's tests on the result. It works with local models through Ollama and with any OpenAI-compatible API.

> [!IMPORTANT]
> Helix is experimental and has not had a security audit. By default, approved commands run directly on your machine. Use the Docker sandbox for code you do not trust, and read [docs/security.md](docs/security.md) first.

## Features

- **Testing**: compiles or parses each file after an edit and runs the project's tests. It tells you when code was changed but not tested.
- **Permissions**: shows each command or diff for approval. You can add allow and deny rules.
- **Sandboxes**: runs commands locally, in a git worktree, in Docker or as WebAssembly.
- **Swarm**: splits a large task among parallel agents and merges their work.
- **Undo**: `/undo` restores the files changed by the last turn.
- **Tools**: file editing, code search, shell, web pages, a small Python interpreter and MCP servers.
- **Memory**: stores notes about a project on your machine and searches them. Turn it off with `--no-memory`.
- **Evals**: 28 coding tasks for comparing models and settings. See [evals/](evals/README.md).

### Limitations

- There is no desktop app or editor integration.
- Outside Docker, commands can read all your files. In every mode except WebAssembly, they can use the network.
- On macOS and Windows, commands can also write anywhere you can.
- MCP servers must run as local programs.
- Small local models often fail at long tasks.

## Installation

### macOS and Linux
```bash
curl -fsSL https://raw.githubusercontent.com/poornachandra24/Helix/main/install.sh | sh
```
Linux needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12). On older systems, use the Docker image.

### Windows (PowerShell)
```powershell
irm https://raw.githubusercontent.com/poornachandra24/Helix/main/install.ps1 | iex
```

### Docker
```bash
docker run -it --rm \
  --user "$(id -u):$(id -g)" \
  -v "$(pwd)":/workspace \
  -e HELIX_HOME=/workspace/.helix \
  ghcr.io/poornachandra24/helix:latest
```

See the [installation guide](docs/installation.md) for building from source and for configuration.

## Usage

```bash
helix                            # open the terminal interface
helix "Fix the failing test"     # do one task, then exit
helix config                     # choose a provider and model
```

### Commands

| Command | Description |
|---------|-------------|
| `/help` | Show all commands |
| `/status` | Show the model, token usage and sandbox |
| `/use <name> [model]` | Switch provider or model |
| `/providers` | List configured providers |
| `/config` | Change the provider and model settings |
| `/thinking [level]` | Set the reasoning effort (`low`, `medium`, `high`, `off` or a token budget) |
| `/verify` | Run the project's tests |
| `/undo` | Restore the files changed by the last turn (git repositories only) |
| `/swarm <goal>` | Split a task among parallel agents |
| `/permissions [clear]` | Show the rules, or withdraw temporary approvals |
| `/auto [on\|off]` | Turn approval prompts off or on |
| `/mcp` | Show MCP servers and their tools |
| `/memory [query]` | Search memory (`--clear` deletes it) |
| `/ontology [cmd]` | Show or edit stored facts (`add`, `link`, `pin`, `unpin`, `forget`, `clear`) |
| `/sessions` | List saved chats |
| `/resume <id>` | Open a saved chat |
| `/clear` | Start a new chat |
| `/forget` | Delete the last exchange |
| `/telemetry [on\|off\|status]` | Turn tracing on or off |
| `/exit` | Quit |

### Keys

- `Alt+Enter`, `Ctrl+J` or a trailing `\` starts a new line.
- `@` completes file names, and `Tab` completes commands.
- `Ctrl+C` stops the current turn. At an empty prompt, press it twice to quit.
- On Linux and macOS you can type while Helix works: `Enter` sends the message, and `Esc` clears it or stops the turn.

## Permissions

Helix asks before it runs a command or changes a file. Press `y` to allow it once, `a` to allow it until you quit, or `n` to decline. Permanent rules go in `config.toml`. Deny rules always win.

```toml
[permissions]
allow = ["bash:cargo test*", "write_file:src/*"]
deny  = ["read_file:.env", "bash:git push*"]
```

On Linux 5.19 and newer, commands can only write to the workspace, temporary directories and package caches. To allow more:

```toml
[confine]
writable = ["~/data"]   # or enabled = false
```

`/undo` also reverts edits you made yourself while the turn was running. Helix prints the command that shows the undone version.

## Testing

Helix detects the test command for Rust, Go, JavaScript, Python and Make projects. Tests run at the end of `helix run`, and failures go back to the model up to three times. In the terminal interface, use `/verify`, or set a command to run the tests after every turn that changes code:

```toml
[verify]
command = "make check"
after_edit = true     # check each file after an edit
```

The model can edit the tests too, so review those changes.

## Swarm

Use `/swarm <goal>` or `helix run --swarm "<goal>"` for a task with independent parts. You approve the plan once. Each agent that edits files works in its own copy of the git repository, and Helix merges the copies one by one. If edits overlap, your files stay as they are and Helix tells you where the copy is.

```toml
[swarm]
max_parallel = 4      # default 4, or 2 for a local Ollama
max_agents = 12       # agents per swarm
max_steps = 40        # model calls per agent
model = "small-model" # default: the active model
```

See [docs/architecture.md](docs/architecture.md) for how files ignored by git are handled.

## Scripts and CI

```bash
helix run "Fix the failing tests" \
  --yes \
  --api-base "$OPENAI_BASE_URL" \
  --api-key "$OPENAI_API_KEY" \
  --model "$MODEL"
```

Without `--yes`, calls that need approval are refused. The exit code is 1 when the run fails.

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
| `--context-window <N>` | `HELIX_CONTEXT_WINDOW` | Context window in tokens |
| `--response-headroom <N>` | `HELIX_RESPONSE_HEADROOM` | Tokens reserved from context for reply (clamped to ≤30% of window) |
| `--image <PATH>` | — | Attach an image file (`.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`) or URL (repeatable) |
| `--swarm` | — | Split the task among parallel subagents |
| `--no-verify` | — | Do not run the project's tests after code changes |
| `--no-memory` | `HELIX_NO_MEMORY` | Turn off memory (nothing is downloaded) |
| `--no-reflection` | `HELIX_NO_REFLECTION` | Turn off the extra model calls that review failed steps |

## MCP servers

List servers in `mcp_config.json`, in the current directory or the config directory. Helix asks before it uses a file that comes with a project. See [docs/mcp_integration.md](docs/mcp_integration.md).

## Tracing

Tracing is off by default. `/telemetry on` sends traces to [Pydantic Logfire](https://pydantic.dev/logfire), a hosted service. Traces contain your prompts, tool arguments and tool output, so leave it off for confidential work. See [docs/telemetry.md](docs/telemetry.md).

## Architecture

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
    Engine -.->|every step| Log[(Local log)]
```

## Development

```bash
cargo build --release
cargo test                          # needs no network or model
python3 evals/run.py --model NAME   # coding tasks with a real model
```

See [docs/contributing.md](docs/contributing.md).

## Documentation

| Document | Contents |
|----------|----------|
| [Installation](docs/installation.md) | Installers, setup and Docker |
| [Security](docs/security.md) | What is protected, what is not, and how to report a vulnerability |
| [Architecture](docs/architecture.md) | Engine, tools, testing, swarm and sandboxes |
| [Context window](docs/context_window_engineering.md) | Token budgets and how long chats are shortened |
| [Memory](docs/memory_architecture.md) | What is stored and how it is searched |
| [MCP](docs/mcp_integration.md) | Connecting servers |
| [Deployment](docs/edge_deployment.md) | Local, Docker and WebAssembly modes |
| [Terminal interface](docs/ux_design.md) | Layout and colors |
| [Skills](docs/skills.md) | Instruction files for the model |
| [Tracing](docs/telemetry.md) | Recorded fields and queries |
| [Plugins](docs/plugin_development.md) | Adding tools |

## Citation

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
