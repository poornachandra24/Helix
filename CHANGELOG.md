# Changelog

All notable changes to the Helix project will be documented in this file. The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [0.6.0](https://github.com/poornachandra24/Helix/compare/v0.5.0...v0.6.0) (2026-11-27)


### Features

* add multimodal image support and harden agent loop for benchmark evaluation ([#36](https://github.com/poornachandra24/Helix/issues/36)) ([eed85b8](https://github.com/poornachandra24/Helix/commit/eed85b81943e63f3a13a0de863369f6cd8501f2c))

## [0.5.0](https://github.com/poornachandra24/Helix/compare/v0.4.0...v0.5.0) (2026-11-18)


### Features

* add harness leaderboard compatibility, reasoning_content preservation, and model limits CLI flags ([#30](https://github.com/poornachandra24/Helix/issues/30)) ([8d927ed](https://github.com/poornachandra24/Helix/commit/8d927ed75d6547d4109703d6e4e539286cbc6940))
* Logfire OpenTelemetry, fine-tuning trajectory schema, CI/CD hardening, and CVE remediation ([#26](https://github.com/poornachandra24/Helix/issues/26)) ([6161e7b](https://github.com/poornachandra24/Helix/commit/6161e7b39daa9cb1f127a6b7718c56f527c52279))


### Bug Fixes

* **ruvector-sona:** ensure non-zero latency in trajectory builder test on high-speed macOS runners ([#29](https://github.com/poornachandra24/Helix/issues/29)) ([460fb83](https://github.com/poornachandra24/Helix/commit/460fb83405da24d655fdf84077cb19653b3bf008))

## [Unreleased]

### Documentation
*   Helix is described as an AI harness throughout, with what sets it apart, its known gaps and when another tool fits better.
*   Corrected claims that were wrong or exaggerated: `cargo install helix` installs an unrelated project, traces are not ready-made DPO pairs and are sent without redaction, token counts are estimates, and the description of the vector quantization.

### Security
*   **Consent is never assumed**: Without a terminal, calls that need approval are refused unless `--yes` or an allow rule covers them. Previously they ran.
*   **`--yes` no longer widens the sandbox**: File tools stay inside the workspace. Use `--allow-outside-workspace` to opt out in `local` and `worktree` mode.
*   **Project MCP servers need trust**: A repository's `mcp_config.json` is ignored until its exact contents are approved. MCP tools ask before each call unless marked read-only.
*   **Private files**: Configuration, session logs and summaries are written with mode `0600`; an existing configuration is tightened on start. Redaction covers more token formats and leaves other text intact.
*   **Docker sandbox**: Host cargo directories are no longer mounted.
*   **Installers verify SHA-256 checksums** and refuse platforms without a prebuilt binary.

*   **Commands write only to the workspace** on Linux (Landlock, kernel 5.19 or newer), plus temporary directories and package caches. Configure with `[confine]`; `--allow-outside-workspace` turns it off.
*   **Typing cannot approve a call**: A prompt that appears while you type ignores keys until you pause.

### Changed (behaviour)
*   **The embedding model is loaded only when needed**, in the background, and dropped after two idle minutes. Helix uses 59 MB at the prompt instead of 251 MB. All projects share one copy in the data directory; before, each project got a 128 MB `.fastembed_cache`, which can be deleted.
*   **Semantic memory works without its model** by searching for keywords.
*   **Worktree mode** starts from uncommitted and untracked files, merges new directories, never overwrites files changed meanwhile, and is no longer switched off depending on words in the prompt.
*   **Tool results carry a status**. Words like "Error" or "User denied" in a file no longer abort a turn or trigger self-correction.
*   **Cancelling or timing out kills commands** with all their child processes; partial output is returned. `bash` accepts `timeout_secs`.
*   **`read_file`** returns numbered lines and pages through long files.
*   **Stable system prompt**: Time, memories and skills moved into the messages so that provider prompt caches work.
*   **Compaction** summarizes omitted messages with the model and always keeps the current request and latest results.
*   **Resuming a session** restores tool calls and results.
*   **Headless runs test code changes** with the project's own tests and send failures back to the model. Use `--no-verify` to skip this.
*   **Approvals use single keys** (`y`, `a`, `n`). Declining asks what to do instead.
*   **A failed `helix run`** prints its error once and exits with code 1.
*   **An invalid `config.toml` is an error** instead of being ignored.
*   **Local Ollama** receives the context window as `num_ctx`, limited to 16,384 tokens unless overridden.

### Added (harness)
*   **Swarm**: parallel subagents with their own context windows and copies of the repository, dependencies, shared notes and three-way merges. `swarm` tool, `/swarm`, `--swarm` and `[swarm]`.
*   **Verification**: compiler and parser errors after each edit, project tests at the end of a turn, `/verify` and `[verify]`.
*   **Input editor**: multi-line input, word and line keys, `@file` completion, persistent history.
*   `helix -c` continues the last session of the current directory; `helix "a goal"` works like `helix run`.
*   Messages typed while Helix works reach the model at its next step; `Esc` stops the turn.
*   Installed dependencies (`node_modules`, virtual environments) are available in worktrees and agent copies.
*   One line per tool call while working, and clear messages for wrong keys, unknown models, rate limits and unreachable servers.
*   `[permissions]` allow/deny rules, approvals for the session with diffs, `/permissions` and `/undo`.
*   `grep` and `glob` tools; full text of shortened outputs can be read back.
*   `AGENTS.md` project instructions.
*   Token usage per turn and session, verification tracking, and both in `--output-trajectory`.
*   Continuation of answers cut off by the output limit; retry without optional parameters a provider rejects.
*   End-to-end tests with a scripted model (`tests/e2e.rs`) and a coding eval suite (`evals/`).

### Fixed (harness)
*   Docker sandbox containers kept running after Helix exited.
*   A command could keep running after a headless run was cancelled.
*   Windows: commands containing double quotes, and line endings in worktrees and `/undo`.
*   Crash when typing after a non-ASCII character.
*   Crash when previewing edits with multi-byte characters.
*   Subagents sent tool results in an invalid message format.
*   JSON examples in an answer were mistaken for tool calls.
*   Helix now starts without semantic memory when the embedding model is unavailable.
*   Session summaries were visible in other workspaces.
*   Docker image build, Intel macOS release build, and release workflow start after a version bump.

### Removed
*   **`workflow` tool**: replaced by `swarm`. Its `.helix_journal.json` could return stale results.
*   **`ruvector-sona` Workspace Crate**: Removed the unused Micro-LoRA query-projection loop, `/optimize` command, and `sona_state.json`/`sona_weights.json` persistence. Retained the plain heuristic `turn_quality` / `dataset.quality_tier` calculation for Logfire telemetry and kept all hybrid memory (`fastembed` + `turbovec` + SQLite FTS5 RRF) and session reflection intact.

### Added
*   **Local User & Workspace Ontology (`src/memory/ontology.rs` & `/ontology`)**: Structured SQLite knowledge graph (`ontology_entities`, `ontology_relations`) with explicit/pinned precedence, relation superseding, provenance, workspace scoping, prompt context injection, and interactive `/ontology [list|add|link|pin|unpin|forget|clear]` REPL management.
*   **Pydantic Monty Code Mode (`run_python`, `src/tools/monty.rs`)**: Embedded `monty v1.7.0` pure-Rust Python sandbox with strict wall-clock/recursion/suspension limits, zero ambient FS/env/network access, explicit OS-call denial, and read-only `read_file`/`list_dir` host callbacks bridged through `SharedSandbox`.
*   **TUI Autonomous Execution Toggle (`/auto`)**: Added `/auto [on|off|toggle|status]` in the REPL with a live `[auto]` prompt badge and an **Execution Mode** row in `/status`.
*   **`/mcp` Status Command**: Displays connected/disconnected MCP servers, registered tool names, active `mcp_config.json` path, and initialization errors.
*   **Mixed-Batch Parallel Tool Dispatch**: Read-only tools in a turn now execute concurrently via `tokio::spawn` even when other calls in the same turn require confirmation; confirmation tools run sequentially in order, and results are returned in exact original call order with a `300s` per-tool timeout guard.
*   **MCP Client Hardening**: Added optional `args` (`#[serde(default)]`), `timeoutSecs` (defaults: `30s` init/list, `60s` call), collision namespacing (`<server>__<tool>` calling original `remote_name`), core-tool shadowing prevention, enforced `confirm_agent_action` on `requiresConfirmation: true` servers, multi-block newline joining, binary/image placeholders, non-object argument rejection, `8_000`-byte output truncation, and per-turn `./mcp_config.json` hot-reload path resolution.
*   **OpenTelemetry & Logfire Subsystem**: Native tracing pipeline backed by Pydantic Logfire with non-blocking Tokio unbounded channels and synchronized shutdown/flush hooks.
*   **Agent Trajectory Fine-Tuning Schema**: Telemetry spans now capture comprehensive training metadata (`dataset.is_training_signal`, `dataset.quality_tier`, `dataset.tools_used`, `dataset.has_healer_retries`, and observation outputs) to extract clean SFT and DPO datasets for small language models (1B–8B).
*   **In-Memory Embedding Cache**: Integrated an in-memory vector cache in `HelixMemoryEngine` for `fastembed-rs` ONNX embeddings, cutting turn startup latency by ~1.5 seconds.
*   **Multi-Agent Workflow Coordination Tools**: Added consensus verification tools and subagent execution primitives.
*   **Interactive `/telemetry` Commands**: Added REPL commands `/telemetry on`, `/telemetry off`, `/telemetry token <token>`, and `/telemetry status` with persistent storage in `config.toml`.

### Changed
*   **OTel Call-Site Noise Filtering**: Applied targeted `EnvFilter` directly to `otel_layer` (`helix=info,tokenizers=off,hyper=off,reqwest=off,h2=off,mio=off,want=off,fastembed=warn`), slashing trace volume by >95% and raising signal purity to >85%.
*   **UTF-8 Safe Telemetry Previews**: Switched tool output preview slicing in `src/core/engine.rs` to `floor_char_boundary(2048)` to prevent panics on multi-byte characters.

### Verification & Test Cases
*   `cargo test --lib`: **59 passed, 0 failed** (5.19s), including:
    *   `tools::mcp::tests::test_mcp_config_defaults_optional_args`
    *   `tools::mcp::tests::test_mcp_integration`
    *   `tools::mcp::tests::test_mcp_multiblock_error_truncation_and_invalid_args`
    *   `tools::mcp::tests::test_mcp_collision_namespacing`
    *   `tools::mcp::tests::test_mcp_init_timeout`
    *   `core::engine::tests::test_mixed_batch_parallel_dispatch_preserves_order`
    *   `memory::tests::test_helix_memory_engine`, `test_embedding_cache_hit_and_eviction`, `test_delete_last_memory`
*   `cargo clippy --all-targets -- -D warnings`: **0 warnings, 0 errors**.

### Security & Dependencies
*   **`serde_json` Security Patch (`1.0.150` → `1.0.157`)**: Resolves `RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`, and `RUSTSEC-2026-0659`.
*   **`cargo audit --no-fetch`**: **0 vulnerabilities** (11 allowed warnings unchanged).
*   **MCP Security Fixes**: Enforced `confirm_agent_action` inside `McpWrappedTool::call()` and blocked MCP tools from shadowing built-in core tools (`bash`, `read_file`, etc.).
*   **Vulnerability Remediation (32 Advisories Cleared)**:
    *   Upgraded `aws-lc-sys` to `0.47.0` (resolves RUSTSEC-2026-0045, RUSTSEC-2026-0046, RUSTSEC-2026-0047, RUSTSEC-2026-0048, RUSTSEC-2026-0044).
    *   Upgraded `quinn-proto` to `0.11.19` & `quinn-udp` to `0.5.16` (resolves RUSTSEC-2026-0341, RUSTSEC-2026-0342, RUSTSEC-2026-0338, RUSTSEC-2026-0340, RUSTSEC-2026-0339, RUSTSEC-2026-0524, RUSTSEC-2026-0523, RUSTSEC-2026-0538).
    *   Upgraded `rustls` to `0.23.46` & `rustls-webpki` to `0.103.17` (resolves RUSTSEC-2026-0349, RUSTSEC-2026-0348, RUSTSEC-2026-0346, RUSTSEC-2026-0285, RUSTSEC-2026-0382).
    *   Upgraded `webpki-roots` and `webpki-root-certs` to `1.0.12` (resolves RUSTSEC-2026-0381, RUSTSEC-2026-0383).
    *   Upgraded `h2` to `0.4.20` (resolves RUSTSEC-2026-0258).
    *   Upgraded `crossbeam-epoch` to `0.9.21` (resolves RUSTSEC-2026-0204).
    *   Upgraded `rkyv` to `0.8.18` (resolves RUSTSEC-2026-0235, RUSTSEC-2026-0234, RUSTSEC-2026-0233).
    *   Upgraded `rusqlite` to `0.41.0` and `libsqlite3-sys` to `0.39.1` (resolves RUSTSEC-2026-0459).
    *   Upgraded `rmcp` to `3.10.0` (resolves RUSTSEC-2026-0462).
    *   Removed unused `ruvllm` dependency and its vulnerable `zip 1.1.4` transitive crate (resolves RUSTSEC-2026-0429, RUSTSEC-2026-0369, RUSTSEC-2026-0368, RUSTSEC-2026-0367).
    *   Configured `.cargo/audit.toml` to track and document `cap-primitives 0.26.1` trailing-slash advisory RUSTSEC-2026-0482 alongside RUSTSEC-2024-0445.

---

## [0.3.0](https://github.com/poornachandra24/Helix/compare/v0.2.0...v0.3.0) (2026-06-21)


### Features

* dynamic MCP hot-reloading, post-mortem reflection, and BM25 hybrid search ([#9](https://github.com/poornachandra24/Helix/issues/9)) ([d719d87](https://github.com/poornachandra24/Helix/commit/d719d8769333ec4a83dff730373b33512782d992))

## [0.2.0] - 2026-06-04

### Added
*   **Stateful Sandboxed Execution**: Transitioned `DockerSandbox` from single-use container spawns to a persistent daemon container, retaining environment states, directory paths, and cargo dependencies.
*   **Workspace Traversal Protection**: Implemented a secure path validator (`resolve_and_validate_path`) that normalizes paths, resolves parent-directory escapes (`..`), canonicalizes symlinks, and validates paths strictly within the workspace.
*   **Thinking Level Control**: Added the `/thinking` command to configure and hot-reload reasoning token budgets. Integrates `"reasoning_effort"` for OpenAI endpoints and `"thinking_budget"` options for Gemini/Ollama endpoints.
*   **Premium Confirmation Cards**: Enhanced authorization prompts with a Comfy-Table card layout that highlights agent tool requests, action descriptions, and payload details.
*   **Async Prompt Interruptibility**: Refactored the REPL prompt loop to use asynchronous non-blocking stdin reads. Users can now press `Ctrl+C` at the prompt to exit immediately, or during generation to cancel execution.
*   **Docker Limits**: Configured static CPU (`1.0`) and Memory (`512m`) limits for the sandbox container to prevent host resource exhaustion.
*   **Wasm Sandbox Mode**: Integrated the `wasmi` interpreter backend to run compiled `.wasm` modules inside an isolated, permissionless virtual guest VM.

### Changed
*   **Context Budgeting**: Replaced character-count heuristics with exact `tiktoken-rs` token counting.
*   **Scraper DOM Extraction**: Upgraded HTML tag stripping to a structure-aware DOM parser, discarding script/style blocks and decoding XML entities.
*   **Response UX Streaming**: Replaced laggy text output with real-time word-wrapped streaming lines, hot-swapping into the final `termimad` markdown response card upon completion.

### Fixed
*   **Ctrl+C Stdin Hangs**: Fixed an issue where pressing `Ctrl+C` at the input prompt printed `^C` without exiting or clearing the line due to blocking stdin reads.
*   **Test Isolation**: Aligned integration and sandbox test suites to write temporary files inside the current workspace `.tmp` directory rather than host `/tmp` to satisfy security checks.

---

## [0.1.0] - 2026-05-17
*   Initial Rust port of the Helix autonomous agent harness.
*   Basic REPL session logs, MCP integration skeleton, and Local sandbox backend.
