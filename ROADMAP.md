# Helix Project Roadmap

What exists and what may come next. Time frames are intentions, not promises.

---

## Completed Milestones & Capabilities

*   **Offline Semantic Memory & Hybrid Retrieval**: Notes from earlier sessions, found by keyword (SQLite FTS5) and by meaning (local `bge-small-en-v1.5` embeddings in a 4-bit `turbovec` index).
*   **Dynamic MCP Hot-Reloading**: `mcp_config.json` is checked after each turn; on a change the servers are restarted and their tools updated.
*   **WASM & Docker Sandboxing**: Commands in one container per session, and WebAssembly modules with a fuel limit.
*   **BLAS Hardware Acceleration**: Static linking with OpenBLAS (Linux) and Accelerate framework (macOS) to speed up similarity calculations.
*   **Session Post-Mortem Reflective Memory**: The model writes a summary when a session ends or is cleared.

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
*   **Provider-Agnostic Heterogeneous Multi-Agent Orchestration**: *(Partly completed)* Parallel subagents with isolated copies exist (`swarm`), on one provider with an optional separate model. Next: support spawning concurrent, isolated child agents inside separate WASI sandboxes, utilizing smaller, specialized models or large models across heterogeneous providers (OpenAI, Anthropic, Ollama, Groq) to collaborate on sub-tasks.
*   **Semantic Knowledge Graph Index**: *(v1 Shipped)* Local user & workspace ontology (`src/memory/ontology.rs`) stored in SQLite (`ontology_entities`, `ontology_relations`) with provenance, superseding edges, explicit/pinned precedence, and `/ontology` REPL management.
*   **Sandboxed Python Code Mode (`run_python`)**: *(Shipped)* Embedded Pydantic Monty (`monty v1.7.0`) interpreter without operating system or network access, with resource limits and controlled `read_file`/`list_dir` workspace callbacks.
*   **GPU & Hardware Inference Acceleration**: Optimize ONNX runtime GPU execution providers for local embedding generation.
