# Helix Project Roadmap

This document outlines the short-term, mid-term, and long-term milestones for the Helix AI harness, focusing on developer extensibility, performance optimization, and robust observability.

---

## Completed Milestones & Capabilities

*   **Offline Semantic Memory & Hybrid Retrieval**: Combined SQLite metadata with a 4-bit Lloyd-Max quantized SIMD vector index (`turbovec`) and offline ONNX `BAAI/bge-small-en-v1.5` embeddings (`fastembed`). Includes lexical FTS5 queries using Reciprocal Rank Fusion (RRF).
*   **Dynamic MCP Hot-Reloading**: A polling-based file integrity monitor that watches `mcp_config.json` post-turn, safely shuts down obsolete server processes, registers updated schemas, and updates LLM capabilities.
*   **WASM & Docker Sandboxing**: Secure, persistent code execution backends utilizing Docker tailing and WASI-metered runtimes with fuel limits.
*   **BLAS Hardware Acceleration**: Static linking with OpenBLAS (Linux) and Accelerate framework (macOS) to speed up similarity calculations.
*   **Session Post-Mortem Reflective Memory**: Automated background agent reflection summarization and index-serialization on session exit or clear.

---

##  Future Milestones

###  Short-Term (Next 1-3 Months): Observability & Diagnostics
*   **OTLP Tracing & Observability**: *(Completed in v0.5.0)* Native OpenTelemetry integration with Pydantic Logfire exporter and fine-tuning trajectory capture.
*   **WASM Sandbox Resource Profiling**: Expose WASM guest execution resource statistics (fuel/gas consumed via `wasmi` and sandbox directory disk footprint) directly into the telemetry subscriber.
*   **TUI Performance Overlay**: Add a lightweight, interactive terminal visualization showing real-time token budgets, memory retrieval quality scores, and tool execution cycles.

###  Mid-Term (Next 3-6 Months): Multimodal & Developer Extensibility
*   **Multimodal Input Support**: *(Completed)* Supports `.png`, `.jpg`, `.jpeg`, `.gif`, and `.webp` images via `--image <PATH>`, `read_image`, and `read_file`, with OpenAI Chat Completions `image_url` and Ollama native `images` payload drivers.
*   **MCP, second step**: Remote servers over HTTP with sign-in, MCP tools for subagents, combined global and project configuration, parallel start and restart after a crash.
*   **WASM/WASI Plugin SDK**: Develop a structured SDK and manifest format allowing developers to write custom tools in Rust, C, or Go, compile them to WebAssembly, and dynamically register them in the sandbox.
*   **Dynamic SLM-Based Context Compaction**: Omitted turns are summarized by the active model since the current development version. Next: use a small local model for it.

###  Long-Term (6+ Months): Concurrency & GPU Acceleration
*   **Provider-Agnostic Heterogeneous Multi-Agent Orchestration**: *(Partly completed)* Parallel subagents with isolated copies exist (`swarm`), on one provider with an optional separate model. Next: support spawning concurrent, isolated child agents inside separate WASI sandboxes, utilizing smaller, specialized models or large models across heterogeneous providers (OpenAI, Anthropic, Ollama, Groq) to collaborate on sub-tasks. The orchestration engine dynamically handles task routing and communication, abstracting away model selection and provider configurations so the user can focus purely on task outcomes regardless of token consumption.
*   **Semantic Knowledge Graph Index**: *(v1 Shipped)* Local user & workspace ontology (`src/memory/ontology.rs`) stored in SQLite (`ontology_entities`, `ontology_relations`) with provenance, superseding edges, explicit/pinned precedence, and `/ontology` REPL management.
*   **Sandboxed Python Code Mode (`run_python`)**: *(Shipped)* Embedded Pydantic Monty (`monty v1.7.0`) bytecode VM with zero ambient OS/network access, strict resource limits, and controlled `read_file`/`list_dir` workspace callbacks.
*   **GPU & Hardware Inference Acceleration**: Optimize ONNX runtime GPU execution providers for local embedding generation.
