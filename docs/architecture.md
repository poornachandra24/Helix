# Helix Architecture Overview

How the harness works: the engine loop, context budget, permissions, sandboxes and memory.

---

## 1. Core Orchestration Engine (`engine.rs`)

The `Engine` calls the model, runs the tools it asks for, returns the results and repeats until the model gives a final answer or a limit is reached:

```mermaid
sequenceDiagram
    participant User as User
    participant Engine as Engine
    participant Memory as Memory
    participant Model as Model
    participant Tools as Tools and sandbox
    participant Verify as Verifier

    User->>Engine: Request
    Engine->>Memory: Search
    Memory-->>Engine: Up to 5 related notes
    loop Until a final answer or the step limit
        User--)Engine: Messages typed during the turn
        Engine->>Engine: Compact the history if it does not fit
        Engine->>Model: System prompt, history and tool descriptions
        alt The model asks for tools
            Model-->>Engine: Tool calls
            Engine->>User: Approval, if the permissions require it
            Engine->>Tools: Run the calls
            Tools-->>Engine: Output and status
            opt A call failed
                Engine->>Model: Describe current state, target state and gap
                Model-->>Engine: Advice, added to the history
            end
            opt Files were edited
                Engine->>Verify: Check the changed files
                Verify-->>Engine: Compiler or parser errors, added to the output
            end
        else The model answers
            Model-->>Engine: Final answer
            opt Code changed and tests should run
                Engine->>Verify: Run the project's tests
                Verify-->>Engine: If they fail: back to the model, up to 3 times
            end
        end
    end
    Engine->>Memory: Store request and answer
    Engine-->>User: Answer, changed files, token usage
```

### Repair of Malformed Tool Calls
If the model writes a tool call that is not valid JSON, the `Engine` tells it what is wrong (`classify_and_diagnose_parse_error`) and lets it try again, up to three times. After that the turn fails.

### Tool Outcomes
Every call returns a status (`Ok`, `Error`, `Timeout`, `Denied`, `Blocked`) next to its text. The engine acts on the status only, never on words in the output. Read-only calls of a step run concurrently; calls that need approval run one at a time. A denied call ends the turn; a call blocked by a deny rule is reported to the model, which may try something else.

### Self-Correction
When a call ends in `Error` or `Timeout`, an extra model call without tools writes down three things, which are added to the conversation:

*   **Current state**: what is done, and why the call failed.
*   **Target state**: what must be true for your request to be fulfilled.
*   **Gap**: what to do next, differently from before.

This happens only after failures, not after every step, to save model calls. Disable it with `--no-reflection`. A command that exits non-zero is not a tool error: the model sees the exit code and output.

### Verification (`verify.rs`)
*   **After an edit** the changed files are checked: `cargo check`, `go vet` or `tsc` for projects, a parser for Python, JavaScript, shell, JSON and TOML. Errors are appended to the result of the edit.
*   **At the end of a turn** that changed code, the project's tests run in headless mode, or whenever `[verify] command` is set. Failures go back to the model, up to three times.
*   **The test commands are chosen when the turn starts**, one per language, so the model cannot swap them for easier ones. The turn only counts as `passed` if the tests of every changed language ran and passed.
*   **Commands the model runs** count as a check only if their exit code means something: `cargo test | tail` or `pytest || true` do not.

The outcome is recorded as `not_needed`, `unverified`, `passed` or `failed`.

### Swarm (`swarm.rs`)

```mermaid
graph LR
    Lead[Lead agent] -->|goal, tasks, dependencies| Plan[Validated plan]
    Plan -->|you approve it once| A[Agent: explore]
    Plan --> B[Agent: edit]
    Plan --> C[Agent: edit]
    A -->|its result| D[Agent: edit, waits for A]
    A & B & C & D <-.->|short notes| Notes[Shared notes]
    B & C & D -->|own copies of the repository| Merge[Three-way merge, one copy at a time]
    Merge -->|changes, conflicts and a short report per agent| Lead
```

The `swarm` tool takes a goal and a list of tasks with a role (`explore` or `edit`) and optional dependencies. Each task runs a full `Engine` with its own context window, session log and tools; subagents cannot start another swarm. Ready tasks run in parallel up to `max_parallel`.

*   **Up**: the lead receives one bounded result with a report per task; full reports are on disk.
*   **Down and across**: each subagent is told the goal, who works on what, and the results of the tasks it depends on. `share_note` passes short notes to the others.
*   **Files**: every editing subagent gets a git worktree that starts from the current files. Finished copies are merged one at a time with a three-way merge per file. A copy with conflicts is kept and reported to the lead.
*   **Cancellation**: `Ctrl+C` stops all subagents. Unfinished copies are not merged.

`TurnScope` (`scope.rs`) carries progress lines, token usage and changed files from subagents to the turn that started them.

### Undo
Before the first call of a turn that may change something, and again after it, the workspace is recorded as a git tree through a temporary index (`checkpoint.rs`). `/undo` restores the files the turn changed and skips any that changed again since. Your index, branches and history are not touched. Changes you make during the turn cannot be told apart from those of commands, so they are undone too; the undone versions stay in git, and Helix prints how to see them. Files ignored by git and repositories cloned by the agent are left alone.

### Messages During a Turn (`steer.rs`)
A thread reads the keyboard while a turn runs. Sent messages wait in a queue that the engine empties before each model call; they are logged as `user_note`. If the turn ends first, they become the next request. After a stop or an error they return to the input line instead.

---

## 2. Context Window Manager (`context.rs`)

Helix keeps each request within the model's context window.

*   **Token Estimate**: `tiktoken-rs` counts the system prompt, tool descriptions and history with OpenAI's `cl100k` tokenizer. For other models the count is approximate.
*   **Response Headroom**: Part of the window (512 to 16,384 tokens, depending on the window and the reasoning level, unless you set `response_headroom`) is kept free for the reply.
*   **Compaction**: Shortens old tool output first, then replaces the oldest messages with a summary. See [context_window_engineering.md](context_window_engineering.md).

---

## 3. Sandboxes (`sandbox.rs`)

Commands run through a `SandboxBackend`. The modes differ a lot in how much they protect; see [security.md](security.md):

```mermaid
graph TD
    Call[Command from the model] --> Mode{sandbox_mode}
    Mode -->|local| Confine[This machine, can write only to the workspace on Linux]
    Mode -->|worktree| Tree[A copy of the repository, with the same limits]
    Mode -->|docker| Docker[One container per session, 512 MB and 1 CPU]
    Mode -->|wasm| Wasm[WebAssembly interpreter without files or network]
    Tree -->|turn succeeded| Merge[Three-way merge into your files]
    Tree -->|conflict or failure| Keep[The copy is kept and its path is shown]
```

### 3.1 Stateful Docker Sandbox
*   **Session Container**: Starts one container (`rust:latest`) per Helix process and removes it when Helix exits, even if Helix is killed. Only the workspace is mounted; caches live inside the container. Commands run through `docker exec` and are killed there when they exceed their time limit.
*   **Resource Constraints**: The container gets `--memory 512m` and `--cpus 1.0`.
*   **User Mapping**: Runs operations as the host's UID/GID to avoid producing files owned by root on the host machine.

### 3.2 Git Worktree Sandbox
The first change of a turn creates a worktree that starts from your current files, including uncommitted and untracked ones. After a successful turn the changes are merged back file by file. If you changed the same file in the meantime, your version stays and the worktree is kept, with its path printed. Executable bits and repositories cloned by the agent are merged too. Files that git ignores are merged only if the agent wrote them with its file tools. If a command changed one, such as `.env`, your version stays and the copy is kept; if a command deleted one, yours stays. Commands can still reach the rest of the machine: this mode protects your files from mistakes, not from hostile code.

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
*   **Optional**: If the embedding model cannot be loaded, memory is searched by keyword only. This is always so on Intel Macs, for which ONNX Runtime has no prebuilt library.

See [memory_architecture.md](memory_architecture.md).

---

## 5. Tracing (`telemetry.rs`)

Off by default. When enabled, OpenTelemetry spans are sent to Pydantic Logfire, including prompts, tool arguments and tool output:

*   **Background Export**: Spans of turns, tool calls and model calls go through a channel to a background task that sends them in batches, so turns do not wait for the network.
*   **Filter**: Spans of HTTP and tokenizer libraries are left out (`helix=info,tokenizers=off,hyper=off,reqwest=off`).
*   **Flush on Exit**: Short commands (`helix run --trace`) send the remaining spans before they exit.
*   **Dynamic Configuration**: Telemetry can be toggled on/off and configured with API tokens at runtime via `/telemetry` without restarting the process.

---

## 6. Records for Evaluation and Training

Each turn gets a quality label (`high`, `medium`, `low`) from simple rules: repaired tool calls, compaction, number of steps, and whether code changes were verified. This helps to pick out examples; it does not prove that an answer was good. See [telemetry.md](telemetry.md) for the fields and their limits.

---

## 7. Cost in Time and Memory

What grows with the length of a session or the size of a repository, and what limits it. Measured on an 8-core laptop.

| Work | Grows with | Limit or measure |
| --- | --- | --- |
| Counting tokens before each step | New messages only: counts of earlier ones are remembered | 100,000 tokens: 37 ms the first time, 0.1 ms in later steps |
| Sending the history | Whole history, as the APIs require | Context window; compaction aims at 80% of it so that it does not run at every step |
| Command output | Output | At most 8 MB per stream is kept in memory; the model sees the start and end |
| Web pages | Page size | The first 5 MB are read |
| Memory search | Memories of the workspace | Top 5; vectors take 200 bytes each |
| Snapshots for `/undo` | Files in the repository; only changed ones are read | 20,000 files: about 50 ms |
| Worktrees | Files in the repository | One per editing agent, at most `max_parallel` at a time |
| Swarm | Agents | At most `max_agents` (12), `max_parallel` at a time; the lead sees a bounded report from each |
