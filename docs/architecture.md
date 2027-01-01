# Architecture

## Engine

`src/core/engine.rs` calls the model, runs the tools it asks for, returns the results and repeats until the model answers or the step limit is reached.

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

### Tool calls

- Each call returns a status: `Ok`, `Error`, `Timeout`, `Denied` or `Blocked`. The engine acts on the status, not on words in the output.
- Read-only calls in the same step run in parallel. Calls that need approval run one at a time.
- If you decline a call, the turn ends. If a deny rule blocks a call, the model is told and can try something else.
- If a call is not valid JSON, the model gets the error and can try again, up to three times.

### After a failed call

When a call ends in `Error` or `Timeout`, one extra model call writes down three things, which are added to the conversation:

- **Current state**: what is done and why the call failed
- **Target state**: what must be true for the request to be fulfilled
- **Gap**: what to do differently next

`--no-reflection` turns this off. A command that exits with an error code does not count as a failed call; the model sees its exit code and output.

### Testing

Implemented in `src/core/verify.rs`.

- **After an edit**, the changed files are checked with `cargo check`, `go vet` or `tsc`, or with a parser for Python, JavaScript, shell, JSON and TOML. Errors are added to the result of the edit.
- **At the end of a turn** that changed code, the project's tests run in `helix run`, and in the terminal interface if `[verify] command` is set. Failures go back to the model up to three times.
- The test commands are chosen when the turn starts, one per language, so the model cannot replace them with easier ones.
- A command run by the model counts as a check only if its exit code is meaningful. `cargo test | tail` and `pytest || true` do not count.

The result is `not_needed`, `unverified`, `passed` or `failed`. It is `passed` only if the tests of every changed language passed.

### Swarm

Implemented in `src/tools/swarm.rs`.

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

The lead agent calls the `swarm` tool with a goal and a list of tasks. Each task has a role, `explore` or `edit`, and can depend on other tasks. Up to `max_parallel` tasks run at the same time. Each has its own context window and tools, and cannot start another swarm.

- Each agent knows the goal, who does what, and the results of the tasks it depends on. Agents can send short notes to each other.
- Each agent that edits gets a git worktree based on the current files. Copies are merged one at a time. A copy with conflicts is kept and reported.
- The lead agent receives a short report from each agent. The full reports are saved on disk.
- `Ctrl+C` stops all agents. Unfinished copies are not merged.

**Files ignored by git:** on Linux and macOS, `node_modules` and virtual environments are linked into each copy, and compiled Rust dependencies are shared. `.env`, `mcp_config.json` and `.cargo/config.toml` are copied. Other ignored files are missing in the copy. A virtual environment with an editable install of the project is not linked, because it would run your code instead of the copy.

### Undo

Helix records the workspace as a git tree before the first change of a turn and again after it (`src/core/checkpoint.rs`). `/undo` restores the files that changed in between and skips files that changed again later. Your index, branches and commits are not touched.

Edits you make during the turn are undone too. The undone versions stay in git, and Helix prints the command to see them. Files ignored by git and repositories cloned by the agent are left alone.

### Messages during a turn

You can type while a turn runs (`src/cli/steer.rs`). The engine reads waiting messages before each model call. If the turn ends first, they become the next request. After a stop or an error, they return to the input line.

## Context window

Helix counts tokens with `tiktoken-rs`, reserves part of the window for the reply, and shortens or summarizes old messages when the rest is full. See [Context window](context_window_engineering.md).

## Sandboxes

```mermaid
graph TD
    Call[Command from the model] --> Mode{sandbox_mode}
    Mode -->|local| Confine[This machine, can write only to the workspace on Linux]
    Mode -->|worktree| Tree[A copy of the repository, with the same limits]
    Mode -->|docker| Docker[One container per run, 512 MB and 1 CPU]
    Mode -->|wasm| Wasm[WebAssembly interpreter without files or network]
    Tree -->|turn succeeded| Merge[Three-way merge into your files]
    Tree -->|conflict or failure| Keep[The copy is kept and its path is shown]
```

See [Security](security.md) for what each mode protects.

### Docker

- Helix starts one `rust:latest` container and removes it on exit, even if Helix is killed.
- Only the workspace is mounted. Caches stay in the container.
- The container is limited to 512 MB of memory and one CPU.
- Commands run with your user and group ID, so no files end up owned by root.

### Worktree

The first change of a turn creates a git worktree from your current files, including uncommitted and untracked ones. After a successful turn, the changes are merged back file by file. If you changed the same file in the meantime, your version stays and the worktree is kept.

- Files ignored by git are merged only if the agent wrote them with its file tools. If a command changed one, your version stays and the worktree is kept. If a command deleted one, yours stays.
- `node_modules`, `.venv` and `venv` are linked, so installing packages in the worktree does not change yours.
- Commands can still reach the rest of the machine. This mode protects against mistakes, not against hostile code.

### Write limits on Linux

In the `local` and `worktree` modes, commands are started under Landlock (`src/tools/confine.rs`), which limits where they and their child processes can write.

### File tools

File tools resolve `..` and symlinks and refuse paths outside the workspace. `--yes` does not change this. `--allow-outside-workspace` does, in the `local` and `worktree` modes only.

## Memory

Text is stored in SQLite and can be searched by keyword and, with a local embedding model, by meaning. See [Memory](memory_architecture.md).

## Tracing

Off by default. See [Tracing](telemetry.md).

## Performance

Measured on a laptop with 8 cores.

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
