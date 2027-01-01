# Changelog

All notable changes to the Helix project will be documented in this file. The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [0.7.0](https://github.com/poornachandra24/Helix/compare/v0.6.0...v0.7.0) (2027-01-01)


### Features

* swarm, verification, permissions, write confinement and a new terminal interface ([#43](https://github.com/poornachandra24/Helix/issues/43)) ([1e71a3b](https://github.com/poornachandra24/Helix/commit/1e71a3bf88135b1013b9a75fa9066237d9918855))


### Bug Fixes

* harden permissions, worktrees and releases, restructure the code and correct the docs ([#46](https://github.com/poornachandra24/Helix/issues/46)) ([aae4030](https://github.com/poornachandra24/Helix/commit/aae4030cdf4814595430993896b54d61a3feb353))

## [Unreleased]

Helix is now described as what it is: an AI harness. You bring the model; Helix runs it on your machine, checks its work and keeps a record. This release adds swarms of parallel agents, verification, real permission rules and a new terminal interface.

### Before you upgrade
*   **Runs without a terminal refuse calls that need approval.** Before, they simply ran. Pass `--yes` or add `allow` rules.
*   **`--yes` no longer lets file tools leave the workspace.** Pass `--allow-outside-workspace` if you rely on that, for example in a benchmark container.
*   **On Linux, commands can only write to the workspace**, temporary directories and package caches. Allow more with `[confine] writable`.
*   **A project's `mcp_config.json` is ignored until you approve it.** In scripts, pass `--trust-project-mcp`.
*   **Headless runs test code changes** with the project's own tests. Pass `--no-verify` to skip this.
*   **An invalid `config.toml` is an error**, and a failed `helix run` exits with code 1.
*   **Removed**: the `workflow` tool (use `swarm`), and the unused `/optimize` command with its `sona_*.json` files.
*   You can delete the 128 MB `.fastembed_cache` directories in your projects. All projects now share one copy of the model.

### Added
*   **Swarm**: parallel subagents with their own context windows and copies of the repository, dependencies, shared notes and three-way merges (`/swarm`, `--swarm`, `[swarm]`).
*   **Verification**: compiler and parser errors after each edit, the project's tests at the end of a turn, `/verify` and `[verify]`. Helix tells you when code was changed but not tested.
*   **Permissions**: `allow` and `deny` rules, approvals for the session with diffs, `/permissions`, and `/undo` for the last turn.
*   **Terminal**: multi-line input, `@file` completion, history, one line per tool call, and messages you type while Helix works. `Esc` stops a turn.
*   **Tools**: `grep`, `glob`, and `run_python`, a small Python interpreter without file, network or process access.
*   `AGENTS.md` project instructions, and a local knowledge graph of facts about you and the project (`/ontology`).
*   `helix -c` continues the last session of the directory; `helix "a goal"` works like `helix run`.
*   `/auto` switches approval prompts on and off; `/mcp` shows servers, tools and errors.
*   Token usage per turn and session. `--output-trajectory` includes it together with the changed files and the test result.
*   **Evals**: 28 coding tasks with hidden checks (`evals/`).

### Changed
*   **Memory use at the prompt fell from 251 MB to 59 MB**, and Helix starts in 0.4 instead of 1.4 seconds. The embedding model is loaded only when needed and dropped after two idle minutes.
*   **After a failed tool call** the model writes down the current state, the target state and how to close the gap, based on your original request.
*   **Worktree mode** starts from uncommitted and untracked files and never overwrites files you changed meanwhile.
*   **Stable system prompt**, so that provider prompt caches work.
*   **Long sessions**: omitted messages are summarized by the model; the current request and latest results always stay.
*   **Cancelling or timing out** kills commands with all their child processes and returns partial output.
*   `read_file` returns numbered lines and pages through long files.
*   Semantic memory works without its model, by keyword. Resumed sessions include tool calls and results.
*   Local Ollama receives the context window as `num_ctx`, limited to 16,384 tokens unless overridden.
*   Long sessions and long lists of sessions are faster: each message is counted once instead of before every step (0.1 instead of 37 ms for 100,000 tokens), and session files are read only when they are shown.
*   `/status`, `/help` and the other lists look the same everywhere. The setup menu rejects numbers that are not numbers instead of clearing the value.
*   `web_fetch` reads at most 5 MB of a page.
*   Read-only tool calls of a step run in parallel. MCP servers can set `timeoutSecs`, and tools with the same name are kept apart.

### Security
*   **Traces no longer contain known credential formats.** Prompts and tool output sent to Logfire are masked like the session logs. Unknown formats are still sent, so leave tracing off for confidential work.
*   Configuration, logs and summaries are readable by you only (`0600`), and more formats of tokens, headers and parameters are masked in them.
*   Keys typed while a question appears cannot approve it, and approvals mask only well-known key formats, so that no part of a command is hidden.
*   Rules for paths apply however a path is written (`../project/.env`, absolute, `~/`, `/workspace/.env` in Docker), and unknown arguments of a call cannot get around them. Approving one exact command never approves others.
*   The question whether to trust a project's MCP servers also shows the environment variables they get.
*   `run_python` may use at most 256 MB of memory.
*   MCP tools ask before each call unless marked read-only, and cannot replace built-in tools.
*   The Docker sandbox no longer mounts host cargo directories. Installers verify SHA-256 checksums.
*   `serde_json` 1.0.157 resolves RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659. Two advisories without a fix remain, both in the WebAssembly sandbox: RUSTSEC-2024-0445 and RUSTSEC-2026-0482.

### Fixed
*   Sandbox containers and commands that kept running after Helix exited or was cancelled.
*   The context window of local Ollama models was guessed instead of read from Ollama.
*   Windows: commands with double quotes, checks after edits, and line endings in worktrees and `/undo`.
*   Windows: the tests of Python projects were started with `python3`, which Windows does not have.
*   Started from a git hook, Helix could work on the wrong repository.
*   Crashes when typing or previewing characters such as `é`, or when a search page contained them.
*   Text from the model could be mistaken for a display command.
*   JSON examples in an answer were mistaken for tool calls, and words like "Error" in a file could abort a turn.
*   Resumed sessions lost the answers to greetings.
*   Session summaries and facts from `/ontology` were visible in other workspaces.
*   Worktree mode and swarms lost files ignored by git that the agent wrote, cloned repositories and executable bits. Commands in a copy can never delete or replace your own ignored files, such as `.env`.
*   Two worktrees created at the same moment could get the same name.
*   `/undo` stopped halfway if the turn had cloned a repository. It now also says how to get an undone version back.
*   `helix run` hung instead of reporting an image that does not exist.
*   Only one language was tested when a turn changed several. JSX in `.js` files was reported as an error.
*   Subagents kept using the old model after `/use`.

### Documentation
*   The README says what sets Helix apart, what it lacks, and when another tool fits better.
*   Corrected claims that were wrong or exaggerated. Most important: `cargo install helix` installs an unrelated project, and traces are not ready-made DPO pairs.

### Tests and releases
*   **Changes to Rust code could skip every check.** The script that looks for documentation-only changes misread them. It is rewritten and has tests of its own.
*   Releases are published only after the full test suite has passed and the end-to-end tests have run against the very programs being released. Archives carry a signed record of where they were built.
*   New end-to-end tests with a scripted model on Linux, macOS and Windows, tests of the interactive terminal, and tests of the Docker sandbox and the real embedding model.
*   The code of the terminal and the configuration is split into small modules. Two dependencies fewer.
*   CI uses actions pinned to exact commits, with read-only access, and audits dependencies every week.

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

## Shipped in 0.5.0 and 0.6.0 without an entry of their own

### Added
*   **OpenTelemetry & Logfire Subsystem**: Native tracing pipeline backed by Pydantic Logfire with non-blocking Tokio unbounded channels and synchronized shutdown/flush hooks.
*   **Agent Trajectory Fine-Tuning Schema**: Telemetry spans now capture comprehensive training metadata (`dataset.is_training_signal`, `dataset.quality_tier`, `dataset.tools_used`, `dataset.has_healer_retries`, and observation outputs) to extract clean SFT and DPO datasets for small language models (1B–8B).
*   **In-Memory Embedding Cache**: Integrated an in-memory vector cache in `HelixMemoryEngine` for `fastembed-rs` ONNX embeddings, cutting turn startup latency by ~1.5 seconds.
*   **Multi-Agent Workflow Coordination Tools**: Added consensus verification tools and subagent execution primitives.
*   **Interactive `/telemetry` Commands**: Added REPL commands `/telemetry on`, `/telemetry off`, `/telemetry token <token>`, and `/telemetry status` with persistent storage in `config.toml`.

### Security & Dependencies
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
