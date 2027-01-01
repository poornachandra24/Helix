# Model Context Protocol (MCP) Integration

Helix supports dynamic tool registration through the **Model Context Protocol (MCP)**. This allows the engine to load external tools (e.g., databases, browser controllers, search engines) at runtime without compiling new Rust code.

---

## Architecture & Data Flow

```mermaid
graph TD
    User[User REPL / CLI] --> HelixEngine[Helix Engine]
    
    subgraph Tooling Layer
        HelixEngine --> ToolRegistry[Tool Registry]
        ToolRegistry --> Native[Native Rust Tools: bash, read_file]
        ToolRegistry --> MCPClient[MCP Client: rmcp]
    end
    
    subgraph External MCP Servers
        MCPClient -->|Spawn subprocess| Postgres[Postgres MCP Server]
        MCPClient -->|Spawn subprocess| Puppeteer[Puppeteer Browser MCP]
    end
```

---

## Execution Flow

When Helix starts up, it reads `mcp_config.json`. The handshake, tools discovery, and execution follow this sequence:

```mermaid
sequenceDiagram
    autonumber
    participant Helix as Helix Engine
    participant SDK as rmcp (MCP Client)
    participant Server as External MCP Process (Node/Python)

    Helix->>SDK: Initialize MCP Registry
    SDK->>Server: Spawn subprocess (stdio piped)
    Server-->>SDK: JSON-RPC handshake established (initialize)
    
    Helix->>SDK: Query available tools (list_all_tools)
    SDK->>Server: {"jsonrpc": "2.0", "method": "tools/list", "id": 1}
    Server-->>SDK: Returns schemas for tools
    SDK-->>Helix: Wrap as dyn Tool & register in ToolRegistry
    
    %% Execution
    Helix->>SDK: call(tool_name, arguments)
    SDK->>Server: {"jsonrpc": "2.0", "method": "tools/call", "params": {...}, "id": 2}
    Server-->>SDK: Returns execution results (content blocks)
    SDK-->>Helix: Returns stringified results
```

---

## Dynamic Registration vs. Context Window Injection

Understanding how tools flow from an external MCP server into the LLM context window is critical for managing performance and token budgets:

1.  **Handshake & Discovery (Dynamic Registration)**:
    -   On startup or configuration hot-reload, Helix reads `mcp_config.json`, spawns the listed server processes (via `stdio` piping), and performs the initialization handshake.
    -   Helix sends a `tools/list` request to each server.
    -   The server returns the JSON Schema definitions for all available tools.
    -   Helix wraps these definitions in a dynamic Rust `dyn Tool` interface and stores them in the memory-bound `ToolRegistry`. At this stage, the tools are **registered** but do not consume any model context space.
2.  **Context Window Injection**:
    -   When a prompt turn starts, Helix dynamically fetches the allowed tools from the `ToolRegistry`.
    -   Helix serializes the parameters and descriptions of these tools into the standard JSON schemas expected by the LLM (under the `tools` payload argument).
    -   Once injected, these schemas occupy actual slots inside the active **LLM Context Window**.
3.  **The Critical Distinction**:
    -   **Registered Tools**: Sit passively in memory and run as local subprocesses. They have a zero-token footprint on the LLM.
    -   **Context-Injected Tools**: Actively consumed by the LLM during inference. They directly exhaust the model's token limit. Therefore, optimizing tool descriptions and schema sizing is a critical task in Context Window Engineering.

---

## Configuration

Helix looks for an `mcp_config.json` configuration file in the following order of precedence:
1.  **Current Directory**: `./mcp_config.json` (re-checked each turn for hot-reload)
2.  **Global Config Directory**: `~/.config/helix/mcp_config.json` on Linux (`~/Library/Preferences/com.helix.helix/mcp_config.json` on macOS)

### Trust
A project's `./mcp_config.json` starts programs chosen by whoever wrote the repository. Helix shows its commands and asks before using it, and asks again whenever the file changes. Until you approve it, the global configuration is used. In scripts, pass `--trust-project-mcp` (or set `HELIX_TRUST_PROJECT_MCP=1`); `--yes` is not enough.

### Example `mcp_config.json`

```json
{
  "mcpServers": {
    "postgres": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-postgres", "postgresql://localhost:5432/helix_db"],
      "requiresConfirmation": true,
      "timeoutSecs": 60
    },
    "puppeteer": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-puppeteer"]
    }
  }
}
```

### Configuration Fields
*   `command`: The executable to run (e.g., `npx`, `python3`, `node`).
*   `args` *(optional, defaults to `[]`)*: Arguments passed to the server process.
*   `env` *(optional)*: Extra environment variables passed to the subprocess.
*   `requiresConfirmation` *(optional)*: Whether this server's tools need approval. By default all do, except those the server marks as read-only. `true` or `false` applies to every tool of the server.
*   `timeoutSecs` *(optional)*: Timeout in seconds for handshake/list (default `30s`) and tool calls (default `60s`).

### Safety & Reliability Guarantees
*   **No Core-Tool Shadowing**: Active MCP tools cannot overwrite built-in Helix tools (`bash`, `read_file`, etc.).
*   **Collision Namespacing**: If two MCP servers expose a tool with the same name, the second is registered as `<server>__<tool>` while still invoking the remote tool by its original name.
*   **Multi-Block & Truncated Output**: Text/resource blocks are joined with newlines, binary/image blocks emit descriptive placeholders, and long responses are shortened; the full text is saved and can be read back.
*   **Live Status**: Run `/mcp` in the REPL to inspect connected servers, registered tool names, and initialization errors.

---

### Current Limits
*   Only servers started as local programs (stdio) are supported, not remote HTTP servers.
*   Subagents of a swarm cannot use MCP tools.
*   A project's configuration replaces the global one; they are not combined.
*   Servers start one after another, and a server that crashes is not restarted.
*   Only tools are supported, not resources or prompts. Images returned by a tool are replaced by a placeholder.

---

## Dynamic Configuration Hot-Reloading

To prevent developers from having to restart active sessions when adding new capabilities, Helix supports zero-downtime hot-reloading for MCP configurations:

1.  After each turn Helix checks whether `mcp_config.json` changed or appeared.
2.  If so, a project file must be approved again (see *Trust*). Then all servers are stopped and started from the new configuration.
3.  Loaded tools that no longer exist are unloaded.
