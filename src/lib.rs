//! # Helix
//!
//! Helix is an open AI harness. Bring any model; Helix runs it on your machine, checks its work and
//! keeps a record of what it did. The model is the replaceable part. The harness is everything
//! around it: tools, permissions, sandboxes, context management, verification and the record.
//!
//! ## System Architecture
//!
//! For a high-level visual flowchart of data ingestion, search routing, reasoning loops, and tool execution, see the [System Architecture diagram in the README](https://github.com/poornachandra24/Helix#system-architecture).
//!
//! ## Search Techniques
//!
//! Semantic memory rests on two published techniques:
//!
//! ### 1. Quantized Vectors
//! The [turbovec](https://github.com/RyanCodrai/turbovec) library by Ryan Codrai stores each
//! embedding with 4 instead of 32 bits per dimension, about an eighth of the size. It follows the
//! idea of [TurboQuant](https://openreview.net/forum?id=V2pWwM6xK4) (Zandieh et al.): a random
//! rotation gives all coordinates a similar distribution, so that one fixed set of quantization
//! levels fits them all and no training on the data is needed.
//!
//! ### 2. Hybrid Search via Reciprocal Rank Fusion (RRF)
//! Keyword and vector results are combined by rank rather than by score, because their scores are
//! not comparable. The method comes from the paper
//! ["Reciprocal Rank Fusion out-performs Condorcet and individual algorithms" by Gordon Cormack et al. (University of Waterloo)](https://dl.acm.org/doi/10.1145/1571941.1572114):
//!
//! ```math
//! RRF(d) = \sum_{m \in M} \frac{1}{k + r_m(d)}
//! ```
//!
//! where <span class="math-inline">M = \{\text{Vector Search}, \text{Lexical FTS5}\}</span>, <span class="math-inline">r_m(d)</span> is the 1-indexed rank of document <span class="math-inline">d</span> within
//! system <span class="math-inline">m</span>, and <span class="math-inline">k</span> is a smoothing constant (typically <span class="math-inline">k=60</span>).
//!
//! ---
//!
//! ## Core Subsystems
//!
//! *   **`core`**: The execution engine, responsible for coordinating tool iterations, metric collection, context compaction, self-correction after failed tool calls, `/undo` checkpoints, and OpenTelemetry / Logfire tracing via `core::telemetry`.
//! *   **`memory`**: Local memory of earlier work, in three parts:
//!     *   **Procedural Knowledge** — advice from the self-correction step after a failed tool call, kept in the conversation.
//!     *   **Episodic Knowledge** — session history and post-mortem LLM-generated reflection summaries written to `<data_dir>/memory/sessions/`.
//!     *   **Long-Term Knowledge** — hybrid retrieval combining quantized semantic vector search (`turbovec` 4-bit TurboQuant, SIMD cosine similarity with in-memory ONNX embedding cache) with lexical FTS5 BM25 full-text search in SQLite, fused via Reciprocal Rank Fusion (RRF).
//! *   **`model`**: Language model interfaces, API provider abstractions, streaming response parsing, and reasoning content extraction.
//! *   **`tools`**: Built-in tools (code search, file editing, shell, web), the permission policy, sandboxed execution backends (Local, git worktree, Docker, metered WebAssembly/WASI via `wasmi`), swarms of parallel subagents, and Model Context Protocol (MCP) client capabilities.
//! *   **`config`**: Credentials, model templates, custom configuration pathways, and setup wizard logic.
//! *   **`cli`**: Prompt input-loop, terminal-adaptive layout renderers, interactive REPL command routing, and stream telemetry display.
//! *   **`error`**: Unified error hierarchy and healer classification metrics.
//!
//! ---
//!
//! ## Installation & Setup
//! Helix runs on macOS, Linux and Windows. Write confinement for commands exists on Linux only, and typing during a turn on Linux and macOS only.
//!
//! 1. **Compile and Run from Source**:
//!    ```bash
//!    cargo build --release
//!    cargo run --release
//!    ```
//! 2. **Script / Container Installation**:
//!    For ready-to-use curl installers (macOS & Linux), PowerShell setups (Windows), or containerized deployments (Docker), see the [Installation Guide](https://github.com/poornachandra24/Helix/blob/main/docs/installation.md) or the repository `README.md`.
//!
//! 3. **Config & Data Directories**:
//!    *   **Linux**: Config is located at `~/.config/helix/config.toml`, database and custom skills under `~/.local/share/helix/`.
//!    *   **macOS**: Config is located at `~/Library/Preferences/com.helix.helix/config.toml`, database and custom skills under `~/Library/Application Support/com.helix.helix/`.
//!    *   **Windows**: Config is located at `%APPDATA%\helix\helix\config\config.toml`, database and custom skills under `%APPDATA%\helix\helix\data\`.
//!
//! ---
//!
//! ## Context Window Engineering
//!
//! A model only knows what is in its context window at the moment of a call. The `core::context`
//! module decides what that is:
//!
//! *   **Token Estimation**: `tiktoken-rs` estimates the size of system prompt, tool schemas and history before each request. It uses an OpenAI tokenizer, so counts for other models are approximate.
//! *   **Response Headroom**: A dedicated output buffer (typically 4,096 tokens) is reserved for the reply.
//! *   **Compaction Algorithm**: When the history no longer fits, large outputs of older tool calls are shortened first. If that is not enough, the oldest messages are replaced by a model-written summary (or a mechanical digest if that call fails); the current request and latest results are always kept.
//!
//! See [docs/context_window_engineering.md](https://github.com/poornachandra24/Helix/blob/main/docs/context_window_engineering.md) for a detailed breakdown.
//!
//! ## Model Context Protocol (MCP) Support
//!
//! Helix can use tools from MCP servers that run as local programs (`stdio`). A tool goes through two
//! stages:
//!
//! *   **Registration**: On boot or hot-reload, Helix spawns MCP server subprocesses, performs the JSON-RPC
//!     `tools/list` handshake, and wraps each discovered schema as a `dyn Tool` in the `ToolRegistry`.
//!     At this stage tools are available to the system but use no tokens.
//! *   **Context Window Injection**: At the start of each prompt turn, Helix serializes the allowed registered
//!     tools into JSON Schema definitions and injects them into the `tools` array of the Chat Completion
//!     payload. Once injected they **directly consume the active context window token budget**.
//!
//! See [docs/mcp_integration.md](https://github.com/poornachandra24/Helix/blob/main/docs/mcp_integration.md) for the full lifecycle diagram.
//!
//! ## OpenTelemetry Tracing & Small-Model Fine-Tuning
//!
//! Tracing is off by default. When enabled, `core::telemetry` sends OpenTelemetry spans, including
//! prompts and tool output, to Pydantic Logfire:
//!
//! *   **Dynamic Exporter**: A background task sends finished spans, so tracing can be switched on and
//!     off while Helix runs.
//! *   **Filter**: Spans of HTTP, I/O and tokenizer libraries are left out.
//! *   **Dataset Labels**: Turns and tool calls carry labels (`dataset.is_training_signal`, `dataset.quality_tier`, `dataset.tools_used`,
//!     `dataset.has_healer_retries`, and outputs) that help to select examples
//!     for training a model.
//!
//! See [docs/telemetry.md](https://github.com/poornachandra24/Helix/blob/main/docs/telemetry.md) for full configuration details.
//!
//! ## Open Source Credits & Dependencies
//!
//! Helix builds on these open-source libraries, among others:
//!
//! *   **Semantic Indexing**: `fastembed` for local ONNX text embeddings, and [turbovec](https://github.com/RyanCodrai/turbovec) by Ryan Codrai for vector search.
//! *   **Hybrid Semantic Memory**: `turbovec` quantized vectors + SQLite FTS5 lexical search + `fastembed` offline embeddings.
//! *   **OpenTelemetry & Observability**: `opentelemetry`, `opentelemetry-otlp`, and `logfire` for tracing.
//! *   **Model Context Protocol (MCP)**: `rmcp` client capabilities for spawning context and tool servers.
//! *   **WASM Sandboxing**: `wasmi` and `wasmi_wasi` for running WebAssembly modules.
//! *   **Terminal UI Orchestration**: `crossterm` for cross-platform raw console support, `termimad` for Markdown rendering, `dialoguer` for interactive setups, and `comfy-table` for output alignment.
//! *   **Async Runtime**: `tokio` and `reqwest` powering asynchronous network operations and API dispatch.
//!
//! ---
//!
//! ## Roadmap
//!
//! See [ROADMAP.md](https://github.com/poornachandra24/Helix/blob/main/ROADMAP.md).

#![allow(clippy::missing_safety_doc)]

pub mod cli;
pub mod config;
pub mod core;
pub mod error;

#[cfg(any(target_os = "linux", target_os = "macos"))]
extern crate blas_src;

pub mod memory;
pub mod model;
pub mod tools;

/// Give large blocks of memory back to the system as soon as they are freed.
///
/// By default glibc keeps them for reuse once a few have been freed. The embedding model is loaded
/// and dropped repeatedly, so Helix would grow each time.
pub fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
        }
        const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
        // SAFETY: only sets a number inside the allocator; called before other threads start.
        unsafe { mallopt(M_MMAP_THRESHOLD, 128 * 1024) };
    }
}

// Compatibility shims for GLIBC 2.38 C23 string parsing functions to run
// precompiled ONNX Runtime on older GLIBC versions (e.g. Ubuntu 22.04 with GLIBC 2.35)
unsafe extern "C" {
    fn strtoll(
        nptr: *const std::ffi::c_char,
        endptr: *mut *mut std::ffi::c_char,
        base: std::ffi::c_int,
    ) -> std::ffi::c_longlong;
    fn strtoull(
        nptr: *const std::ffi::c_char,
        endptr: *mut *mut std::ffi::c_char,
        base: std::ffi::c_int,
    ) -> std::ffi::c_ulonglong;
    fn strtol(
        nptr: *const std::ffi::c_char,
        endptr: *mut *mut std::ffi::c_char,
        base: std::ffi::c_int,
    ) -> std::ffi::c_long;
}

#[doc(hidden)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __isoc23_strtoll(
    nptr: *const std::ffi::c_char,
    endptr: *mut *mut std::ffi::c_char,
    base: std::ffi::c_int,
) -> std::ffi::c_longlong {
    unsafe { strtoll(nptr, endptr, base) }
}

#[doc(hidden)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __isoc23_strtoull(
    nptr: *const std::ffi::c_char,
    endptr: *mut *mut std::ffi::c_char,
    base: std::ffi::c_int,
) -> std::ffi::c_ulonglong {
    unsafe { strtoull(nptr, endptr, base) }
}

#[doc(hidden)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __isoc23_strtol(
    nptr: *const std::ffi::c_char,
    endptr: *mut *mut std::ffi::c_char,
    base: std::ffi::c_int,
) -> std::ffi::c_long {
    unsafe { strtol(nptr, endptr, base) }
}
