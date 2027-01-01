# Helix Architecture Overview

This document provides a comprehensive technical breakdown of the Helix core runtime architecture, detailing engine orchestration, token-based context budgeting, permissions, sandboxed execution, and semantic memory.

---

## 1. Core Orchestration Engine (`engine.rs`)

The `Engine` struct orchestrates the autonomous agent reasoning-action trajectory loop. Rather than a simple prompt-response flow, Helix executes a stateful multi-step loop:

```mermaid
sequenceDiagram
    participant User as User / REPL
    participant Engine as Orchestration Engine
    participant Model as Model Adapter
    participant Tools as Tool Registry
    participant Memory as Semantic Memory

    User->>Engine: Input Query
    Engine->>Memory: Retrieve contextual memories
    Memory-->>Engine: 5 relevant memory vectors
    loop Reason & Act (up to Max Iterations)
        Engine->>Model: Request completions (with history + tools)
        Model-->>Engine: Thoughts + Tool Call JSON / Final text
        alt Tool Call Requested
            Engine->>Tools: Dispatch tool (permission policy, then sandbox)
            Tools-->>Engine: Tool stdout / stderr
        else Final Answer
            Note over Engine: Exit reasoning loop
        end
    end
    Engine->>User: Stream & Swap Markdown Card
```

### Self-Healing Parser
If the LLM outputs malformed tool call JSON, the `Engine` captures the parsing error, executes `classify_and_diagnose_parse_error`, and automatically sends a correction prompt to the model (up to 3 retries) before failing, ensuring high agent reliability.

### Tool Outcomes
Every call returns a status (`Ok`, `Error`, `Timeout`, `Denied`, `Blocked`) next to its text. The engine acts on the status only, never on words in the output. Read-only calls of a step run concurrently; calls that need approval run one at a time. A denied call ends the turn; a call blocked by a deny rule is reported to the model, which may try something else.

### Self-Correction
When a call ends in `Error` or `Timeout`, a short extra model call without tools explains what went wrong, and its advice is added to the conversation. Disable it with `--no-reflection`. A command that exits non-zero is not a tool error: the model sees the exit code and output.

### Verification (`verify.rs`)
*   **After an edit** the changed files are checked: `cargo check`, `go vet` or `tsc` for projects, a parser for Python, JavaScript, shell, JSON and TOML. Errors are appended to the result of the edit.
*   **At the end of a turn** that changed code, the project's tests run in headless mode, or whenever `[verify] command` is set. Failures go back to the model, up to three times.
*   **The test command is chosen when the turn starts**, so the model cannot swap it for an easier one.
*   **Commands the model runs** count as a check only if their exit code means something: `cargo test | tail` or `pytest || true` do not.

The outcome is recorded as `not_needed`, `unverified`, `passed` or `failed`.

### Swarm (`swarm.rs`)
The `swarm` tool takes a goal and a list of tasks with a role (`explore` or `edit`) and optional dependencies. Each task runs a full `Engine` with its own context window, session log and tools; subagents cannot start another swarm. Ready tasks run in parallel up to `max_parallel`.

*   **Up**: the lead receives one bounded result with a report per task; full reports are on disk.
*   **Down and across**: each subagent is told the goal, who works on what, and the results of the tasks it depends on. `share_note` passes short notes to the others.
*   **Files**: every editing subagent gets a git worktree that starts from the current files. Finished copies are merged one at a time with a three-way merge per file. A copy with conflicts is kept and reported to the lead.
*   **Cancellation**: `Ctrl+C` stops all subagents. Unfinished copies are not merged.

`TurnScope` (`scope.rs`) carries progress lines, token usage and changed files from subagents to the turn that started them.

### Undo
Before the first call of a turn that may change something, and again after it, the workspace is recorded as a git tree through a temporary index (`checkpoint.rs`). `/undo` restores the files the turn changed and skips any that changed again since. Your index, branches and history are not touched.

### Messages During a Turn (`steer.rs`)
A thread reads the keyboard while a turn runs. Sent messages wait in a queue that the engine empties before each model call; they are logged as `user_note`. If the turn ends first, they become the next request. After a stop or an error they return to the input line instead.

---

## 2. Context Window Manager (`context.rs`)

Helix manages exact token-budget allocations dynamically to prevent API payload overflows (`400 Bad Request`).

*   **Exact Token Estimation**: Utilizes `tiktoken-rs` to count tokens exactly for the system prompt, tool descriptors, and active chat history.
*   **Response Headroom**: Allocates dedicated buffer headroom (e.g., 4,096 tokens) to guarantee the model has enough output space to complete reasoning chains.
*   **Compaction**: Shortens old tool output first, then replaces the oldest messages with a summary. See [context_window_engineering.md](context_window_engineering.md).

---

## 3. Persistent Sandboxing (`sandbox.rs`)

To securely execute code generated by the model, Helix implements several sandbox backends managed through the `SandboxBackend` trait:

```
                  ┌─────────────────┐
                  │ SandboxBackend  │
                  └────────┬────────┘
                           │
         ┌─────────────────┼─────────────────┐
         ▼                 ▼                 ▼
  ┌─────────────┐   ┌─────────────┐   ┌─────────────┐
  │ Local Mode  │   │ Docker Mode │   │ Wasm Mode   │
  └─────────────┘   ┌─────────────┐   └─────────────┘
                    │ Stateful Daemon
                    │ Cpu/Mem Limits
                    │ Path Validations
```

### 3.1 Stateful Docker Sandbox
*   **Session Container**: Starts one container (`rust:latest`) per Helix process and removes it when Helix exits, even if Helix is killed. Only the workspace is mounted; caches live inside the container. Commands run through `docker exec` and are killed there when they exceed their time limit.
*   **Resource Constraints**: Constrains execution to `--memory 512m` and `--cpus 1.0` to guard against host resource exhaustion.
*   **User Mapping**: Runs operations as the host's UID/GID to avoid producing files owned by root on the host machine.

### 3.2 Git Worktree Sandbox
The first change of a turn creates a worktree that starts from your current files, including uncommitted and untracked ones. After a successful turn the changes are merged back file by file. If you changed the same file in the meantime, your version stays and the worktree is kept, with its path printed. Commands can still reach the rest of the machine: this mode protects your files from mistakes, not from hostile code.

Installed dependencies are not copied: `node_modules`, `.venv` and `venv` become real directories whose entries link to the originals, so that installing or removing packages in the worktree leaves yours alone.

### 3.3 Write Confinement (`confine.rs`)
On Linux, shell commands in the `local` and `worktree` modes are started from a short-lived thread that restricted itself with Landlock. The command and its children inherit the restriction; Helix itself is not affected. See [security.md](security.md) for what is writable.

### 3.4 Workspace Path Traversal Protection
All file-system tools (`read_file`, `read_image`, `write_file`, `str_replace`, `list_dir`) route paths through the `resolve_and_validate_path` safety check:
1.  Target paths are joined to the workspace root.
2.  Components are normalized (resolving `..` paths to block parent-directory escapes).
3.  Both the workspace base and target paths are canonicalized (resolving symlinks).
4.  The result must lie inside the workspace; otherwise the call fails with `Access Denied`. Approval settings such as `--yes` do not change this. `--allow-outside-workspace` lifts it for the `local` and `worktree` modes only.

---

## 4. Semantic Memory

*   **Vector Engine (`turbovec`)**: A SQLite database (metadata, FTS5) and a 4-bit TurboQuant vector index store past turns and session summaries, scoped to the workspace.
*   **Optional**: If the embedding model cannot be loaded, Helix runs without memory.

See [memory_architecture.md](memory_architecture.md).

---

## 5. OpenTelemetry & Logfire Tracing Subsystem (`telemetry.rs`)

Helix integrates a native, non-blocking OpenTelemetry layer backed by Pydantic Logfire:

*   **Asynchronous Channel Pipeline**: Spans from engine execution loops, tool dispatches, and model calls are routed via an internal Tokio `mpsc::unbounded_channel` to a background batching exporter, preventing network I/O from introducing latency into user REPL turns.
*   **Target Noise Filtering**: Standard subscriber layers often collect thousands of micro-spans from low-level dependencies. Helix enforces an explicit `EnvFilter` directly on the OpenTelemetry layer (`helix=info,tokenizers=off,hyper=off,reqwest=off`), eliminating character-level tokenizer replacements and socket polling spans (>95% reduction in trace payload).
*   **Synchronized Flush & Shutdown**: Short-lived commands (`helix run --trace`) utilize `telemetry.flush().await` with `tokio::sync::oneshot` channels to ensure zero span loss upon process exit.
*   **Dynamic Configuration**: Telemetry can be toggled on/off and configured with API tokens at runtime via `/telemetry` without restarting the process.

---

## 6. Agent Trajectory Telemetry for Model Fine-Tuning (SFT & DPO)

Every executed turn is structured to serve directly as high-signal dataset examples for fine-tuning small language models (1B–8B parameters):

*   **SFT Trajectory Structure**: Spans capture the prompt (`input`), model thoughts/step iterations, structured tool calls (`tool.name`, `tool.args`), environment observations (`tool.output`, `tool.error`), and final completion (`output`).
*   **Preference Alignment (DPO/RLHF)**: Each turn is labeled with `dataset.quality_tier` (`"high"`, `"medium"`, `"low"`) derived from healer retries, compaction, step count and whether code changes were verified, enabling direct extraction of `chosen` vs `rejected` pairs.
*   **Fast Extraction**: Spans are tagged with `dataset.is_training_signal = true` and `dataset.tools_used` for 1-line SQL extraction over Logfire's DataFusion MCP interface.

For full schema definitions and SQL queries, see [docs/telemetry.md](telemetry.md).
