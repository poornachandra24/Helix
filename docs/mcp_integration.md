# MCP servers

Helix can use tools from [Model Context Protocol](https://modelcontextprotocol.io) servers that run as local programs.

## Configuration

Helix reads `mcp_config.json` from the current directory. If there is none, it uses the one in the configuration directory (`~/.config/helix/` on Linux, `~/Library/Preferences/com.helix.helix/` on macOS).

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

| Field | Description |
|---|---|
| `command` | Program to run |
| `args` | Its arguments (optional) |
| `env` | Extra environment variables (optional) |
| `requiresConfirmation` | Whether the tools of this server need approval (optional). By default all do, except those the server marks as read-only. |
| `timeoutSecs` | Time limit in seconds (optional). The default is 30 for connecting and 60 for a tool call. |

After each turn Helix checks whether the file changed. If it did, all servers are restarted with the new configuration.

`/mcp` shows the servers, their tools and any errors.

## Trust

A project's `mcp_config.json` starts programs chosen by the author of the repository. Helix shows the commands and environment variables and asks before it uses the file. It asks again when the file changes. Until you approve it, the global configuration is used.

In scripts, pass `--trust-project-mcp` or set `HELIX_TRUST_PROJECT_MCP=1`. `--yes` is not enough.

## How it works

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

- The descriptions of all connected tools are sent with every model call and use tokens. Connect only the servers you need.
- MCP tools cannot replace built-in tools such as `bash`.
- If two servers have a tool with the same name, the second one is called `<server>__<tool>`.
- Long results are shortened for the model. The full text is saved and can be read back.

## Current limits

- Remote HTTP servers are not supported.
- Agents in a swarm cannot use MCP tools.
- The project and global configurations are not combined.
- Servers start one after another, and a server that crashes is not restarted.
- Resources and prompts are not supported. Images are replaced by a placeholder.
