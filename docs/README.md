# Helix Documentation

Helix is an open AI harness: the software around a language model that gives it tools, limits what it can do, checks its work and records what happened. These pages explain how each part works and where its limits are. For an overview, start with the [main README](../README.md).

## Subsystems

1.  **[Local Semantic Memory Architecture](memory_architecture.md)**
    *   How earlier work is stored locally and found again, by keyword and by meaning.
    *   Diagrams of search and storage.
    *   Contains measured memory use and how to check it.

2.  **[Model Context Protocol (MCP) Client Subsystem](mcp_integration.md)**
    *   How tools from external servers are loaded, trusted and called, and what is not supported yet.
    *   Configuration reference and example.

3.  **[Terminal UI Design System](ux_design.md)**
    *   Covers dynamic terminal-width layout, box math formulas, color token definitions, and word-wrap implementation.
    *   Documents the two-tone conversation box scheme (blue `You` / yellow `Helix`), post-response footnote format, verification footnote, and agent loop counter.
    *   Explains why top borders are split into separate `print!` calls to prevent ANSI color bleed.

4.  **[Skill Registry Subsystem](skills.md)**
    *   Instruction files (`.md`, `.txt`) in your data directory.
    *   The model loads one when a task calls for it; unused skills cost no context.

5.  **[Tracing](telemetry.md)**
    *   What is sent to Pydantic Logfire when tracing is on, and what that means for privacy.
    *   The recorded fields, and how to use them as training data.

## Guides & Setup

6.  **[Installation & Setup Guide](installation.md)**
    *   One-liner installer scripts for macOS, Linux, and Windows.
    *   Interactive command-line setup wizard, custom configuration details, and troubleshooting steps.

7.  **[Core Architecture Overview](architecture.md)**
    *   The engine loop, tool calls, verification, swarm, context budget and sandboxes.

8.  **[Plugin & Extension Development](plugin_development.md)**
    *   A guide on building custom native Rust tools, configuring external MCP servers, and writing natural-language Markdown skills.

9.  **[Deployment Guide](edge_deployment.md)**
    *   Running commands locally, in a Docker container or as WebAssembly modules.

10. **[Versioning & Contribution Guide](contributing.md)**
    *   Guidelines on semantic versioning, distribution pipelines, and developer pull request lifecycle checklists.
