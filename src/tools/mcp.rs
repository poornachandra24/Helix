use crate::tools::Tool;
use crate::tools::policy::ApprovalRequest;
use anyhow::Result;
use async_trait::async_trait;
use rmcp::{
    Peer,
    model::{CallToolRequestParams, ContentBlock, ResourceContents},
    serve_client,
    service::{RoleClient, RunningService},
    transport::TokioChildProcess,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

const DEFAULT_MCP_INIT_TIMEOUT_SECS: u64 = 30;
const DEFAULT_MCP_CALL_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub env: Option<HashMap<String, String>>,
    /// Whether this server's tools need approval. By default every tool does, except those the
    /// server marks as read-only.
    pub requires_confirmation: Option<bool>,
    /// Optional timeout in seconds for MCP initialize/list/call requests.
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

#[derive(Debug, Clone)]
pub struct McpServerStatus {
    pub name: String,
    pub connected: bool,
    pub tool_names: Vec<String>,
    pub error: Option<String>,
}

/// A wrapper that makes an MCP tool look like a native Helix tool.
pub struct McpWrappedTool {
    /// Registered name inside Helix (namespaced as `<server>__<tool>` only on collision).
    pub name: String,
    /// Original tool name exposed by the remote MCP server.
    pub remote_name: String,
    /// Name of the MCP server providing this tool.
    pub server_name: String,
    pub description: String,
    pub input_schema: Value,
    pub peer: Peer<RoleClient>,
    pub requires_confirmation: bool,
    pub call_timeout: Duration,
}

#[async_trait]
impl Tool for McpWrappedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> Value {
        self.input_schema.clone()
    }

    fn requires_confirmation(&self) -> bool {
        self.requires_confirmation
    }

    fn timeout(&self, _args: &Value) -> Duration {
        self.call_timeout + Duration::from_secs(5)
    }

    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        Ok(self.requires_confirmation.then(|| ApprovalRequest {
            summary: format!(
                "Call MCP tool '{}' on server '{}'",
                self.remote_name, self.server_name
            ),
            details: serde_json::to_string_pretty(args).ok(),
        }))
    }

    async fn call(&self, args: Value) -> Result<String> {
        let json_args = match args {
            Value::Object(map) => Some(map),
            Value::Null => None,
            other => {
                anyhow::bail!(
                    "Invalid arguments for MCP tool '{}': expected a JSON object, got {}",
                    self.name,
                    other
                );
            }
        };

        let mut params = CallToolRequestParams::new(self.remote_name.clone());
        if let Some(args) = json_args {
            params = params.with_arguments(args);
        }

        let result = tokio::time::timeout(self.call_timeout, self.peer.call_tool(params))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "MCP tool '{}' on server '{}' timed out after {}s",
                    self.name,
                    self.server_name,
                    self.call_timeout.as_secs()
                )
            })??;

        let mut parts: Vec<String> = Vec::new();
        for content_block in &result.content {
            match content_block {
                ContentBlock::Text(t) => {
                    parts.push(t.text.clone());
                }
                ContentBlock::Resource(r) => match &r.resource {
                    ResourceContents::TextResourceContents { text: t, .. } => {
                        parts.push(t.clone());
                    }
                    ResourceContents::BlobResourceContents { uri, mime_type, .. } => {
                        parts.push(format!(
                            "[Binary resource: {} ({})]",
                            uri,
                            mime_type.as_deref().unwrap_or("application/octet-stream")
                        ));
                    }
                    _ => {}
                },
                ContentBlock::Image(img) => {
                    parts.push(format!(
                        "[Image content: {} ({} base64 bytes)]",
                        img.mime_type,
                        img.data.len()
                    ));
                }
                _ => {}
            }
        }

        let text = crate::tools::output::fit(parts.join("\n"), "MCP OUTPUT");

        if result.is_error.unwrap_or(false) {
            anyhow::bail!("MCP tool error ({}): {}", self.name, text);
        }

        Ok(text)
    }
}

/// Global registry/holder for spawned MCP services.
pub struct McpRegistry {
    pub services: Vec<RunningService<RoleClient, ()>>,
    pub statuses: Vec<McpServerStatus>,
}

impl Default for McpRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl McpRegistry {
    pub fn new() -> Self {
        Self {
            services: Vec::new(),
            statuses: Vec::new(),
        }
    }

    /// Load config from a file, spawn servers, and return wrapped tools.
    pub async fn load_and_initialize(&mut self, config_path: &Path) -> Result<Vec<McpWrappedTool>> {
        self.statuses.clear();
        if !config_path.exists() {
            return Ok(Vec::new());
        }

        let content = std::fs::read_to_string(config_path)?;
        self.initialize(&content).await
    }

    /// Spawn the servers described by `config_json` and return their wrapped tools.
    pub async fn initialize(&mut self, config_json: &str) -> Result<Vec<McpWrappedTool>> {
        self.statuses.clear();
        let config: McpConfig = serde_json::from_str(config_json)?;
        let mut wrapped_tools = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();

        // Deterministic server initialization order
        let mut servers: Vec<(String, McpServerConfig)> = config.mcp_servers.into_iter().collect();
        servers.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, server_config) in servers {
            println!("🔌 [MCP] Initializing server '{}'...", name);
            let init_timeout = Duration::from_secs(
                server_config
                    .timeout_secs
                    .unwrap_or(DEFAULT_MCP_INIT_TIMEOUT_SECS),
            );
            let call_timeout = Duration::from_secs(
                server_config
                    .timeout_secs
                    .unwrap_or(DEFAULT_MCP_CALL_TIMEOUT_SECS),
            );

            let mut cmd = Command::new(&server_config.command);
            cmd.args(&server_config.args);
            if let Some(env) = &server_config.env {
                cmd.envs(env);
            }

            let transport = match TokioChildProcess::new(cmd) {
                Ok(t) => t,
                Err(e) => {
                    let msg = format!("Failed to spawn child process: {}", e);
                    eprintln!("⚠️  [MCP] {} for server '{}'", msg, name);
                    self.statuses.push(McpServerStatus {
                        name,
                        connected: false,
                        tool_names: Vec::new(),
                        error: Some(msg),
                    });
                    continue;
                }
            };

            let running_service =
                match tokio::time::timeout(init_timeout, serve_client((), transport)).await {
                    Ok(Ok(svc)) => svc,
                    Ok(Err(e)) => {
                        let msg = format!("Handshake failed: {}", e);
                        eprintln!("⚠️  [MCP] {} for server '{}'", msg, name);
                        self.statuses.push(McpServerStatus {
                            name,
                            connected: false,
                            tool_names: Vec::new(),
                            error: Some(msg),
                        });
                        continue;
                    }
                    Err(_) => {
                        let msg = format!("Handshake timed out after {}s", init_timeout.as_secs());
                        eprintln!("⚠️  [MCP] {} for server '{}'", msg, name);
                        self.statuses.push(McpServerStatus {
                            name,
                            connected: false,
                            tool_names: Vec::new(),
                            error: Some(msg),
                        });
                        continue;
                    }
                };

            let peer = running_service.peer().clone();
            match tokio::time::timeout(init_timeout, peer.list_all_tools()).await {
                Ok(Ok(tools)) => {
                    let mut server_tool_names = Vec::new();
                    for t in tools {
                        let remote_name = t.name.to_string();
                        let registered_name = if seen_names.contains(&remote_name) {
                            let namespaced = format!("{}__{}", name, remote_name);
                            eprintln!(
                                "⚠️  [MCP] Tool name collision for '{}'; registering as '{}'",
                                remote_name, namespaced
                            );
                            namespaced
                        } else {
                            remote_name.clone()
                        };
                        seen_names.insert(registered_name.clone());

                        let read_only = t
                            .annotations
                            .as_ref()
                            .and_then(|a| a.read_only_hint)
                            .unwrap_or(false);
                        let schema_val = serde_json::to_value(&t.input_schema)?;
                        server_tool_names.push(registered_name.clone());
                        wrapped_tools.push(McpWrappedTool {
                            name: registered_name.clone(),
                            remote_name,
                            server_name: name.clone(),
                            description: t.description.unwrap_or_default().to_string(),
                            input_schema: schema_val,
                            peer: peer.clone(),
                            requires_confirmation: server_config
                                .requires_confirmation
                                .unwrap_or(!read_only),
                            call_timeout,
                        });
                        println!("   ↳ Registered MCP tool: {}", registered_name);
                    }
                    self.statuses.push(McpServerStatus {
                        name,
                        connected: true,
                        tool_names: server_tool_names,
                        error: None,
                    });
                    self.services.push(running_service);
                }
                Ok(Err(e)) => {
                    let msg = format!("Failed to list tools: {}", e);
                    eprintln!("⚠️  [MCP] {} for server '{}'", msg, name);
                    self.statuses.push(McpServerStatus {
                        name,
                        connected: false,
                        tool_names: Vec::new(),
                        error: Some(msg),
                    });
                }
                Err(_) => {
                    let msg = format!("Listing tools timed out after {}s", init_timeout.as_secs());
                    eprintln!("⚠️  [MCP] {} for server '{}'", msg, name);
                    self.statuses.push(McpServerStatus {
                        name,
                        connected: false,
                        tool_names: Vec::new(),
                        error: Some(msg),
                    });
                }
            }
        }

        Ok(wrapped_tools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_mcp_integration() {
        let temp_dir = TempDir::new().unwrap();
        let script_path = temp_dir.path().join("mock_mcp.py");
        let config_path = temp_dir.path().join("mcp_config.json");

        let mock_python = r#"
import sys
import json

for line in sys.stdin:
    if not line.strip():
        continue
    try:
        req = json.loads(line)
        method = req.get("method")
        req_id = req.get("id")

        if method == "initialize":
            res = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "mock-mcp-server",
                        "version": "1.0.0"
                    }
                }
            }
            sys.stdout.write(json.dumps(res) + "\n")
            sys.stdout.flush()
        elif method == "tools/list":
            res = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": [
                        {
                            "name": "mock_echo",
                            "description": "Echoes back the input",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "message": {
                                        "type": "string"
                                    }
                                }
                            }
                        }
                    ]
                }
            }
            sys.stdout.write(json.dumps(res) + "\n")
            sys.stdout.flush()
        elif method == "tools/call":
            args = req.get("params", {}).get("arguments", {})
            msg = args.get("message", "default")
            res = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": f"Echo: {msg}"
                        }
                    ],
                    "isError": False
                }
            }
            sys.stdout.write(json.dumps(res) + "\n")
            sys.stdout.flush()
    except Exception as e:
        sys.stderr.write(f"Error: {e}\n")
        sys.stderr.flush()
"#;

        std::fs::write(&script_path, mock_python).unwrap();

        let config_json = format!(
            r#"{{
                "mcpServers": {{
                    "mock-server": {{
                        "command": "python3",
                        "args": ["{}"]
                    }}
                }}
            }}"#,
            script_path.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&config_path, config_json).unwrap();

        let mut registry = McpRegistry::new();
        let tools = registry.load_and_initialize(&config_path).await.unwrap();

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mock_echo");
        assert_eq!(tools[0].description(), "Echoes back the input");

        // Call the tool
        let args = serde_json::json!({
            "message": "Hello MCP!"
        });
        let result = tools[0].call(args).await.unwrap();
        assert_eq!(result, "Echo: Hello MCP!");
        assert_eq!(registry.statuses.len(), 1);
        assert!(registry.statuses[0].connected);
        assert_eq!(registry.statuses[0].tool_names, vec!["mock_echo"]);
    }

    #[test]
    fn test_mcp_config_defaults_optional_args() {
        let json = r#"{
            "mcpServers": {
                "minimal": {
                    "command": "echo"
                }
            }
        }"#;
        let cfg: McpConfig = serde_json::from_str(json).unwrap();
        let srv = cfg.mcp_servers.get("minimal").unwrap();
        assert!(srv.args.is_empty());
        assert_eq!(srv.timeout_secs, None);
    }

    #[tokio::test]
    async fn test_mcp_multiblock_error_truncation_and_invalid_args() {
        let temp_dir = TempDir::new().unwrap();
        let script_path = temp_dir.path().join("mock_mcp_edge.py");
        let config_path = temp_dir.path().join("mcp_config.json");

        let mock_python = r#"
import sys, json

for line in sys.stdin:
    if not line.strip():
        continue
    req = json.loads(line)
    method = req.get("method")
    req_id = req.get("id")
    if method == "initialize":
        res = {"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "edge", "version": "1.0.0"}
        }}
    elif method == "tools/list":
        res = {"jsonrpc": "2.0", "id": req_id, "result": {"tools": [
            {"name": "multi", "description": "multi", "inputSchema": {"type": "object"}},
            {"name": "fail_tool", "description": "fail", "inputSchema": {"type": "object"}},
            {"name": "huge", "description": "huge", "inputSchema": {"type": "object"}}
        ]}}
    elif method == "tools/call":
        tname = req["params"]["name"]
        if tname == "multi":
            res = {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [
                    {"type": "text", "text": "line1"},
                    {"type": "text", "text": "line2"}
                ],
                "isError": False
            }}
        elif tname == "fail_tool":
            res = {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text", "text": "boom"}],
                "isError": True
            }}
        else:
            res = {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text", "text": "x" * 12000}],
                "isError": False
            }}
    else:
        continue
    sys.stdout.write(json.dumps(res) + "\n")
    sys.stdout.flush()
"#;
        std::fs::write(&script_path, mock_python).unwrap();
        let config_json = format!(
            r#"{{"mcpServers": {{"edge": {{"command": "python3", "args": ["{}"]}}}}}}"#,
            script_path.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&config_path, config_json).unwrap();

        let mut registry = McpRegistry::new();
        let tools = registry.load_and_initialize(&config_path).await.unwrap();
        assert_eq!(tools.len(), 3);

        let multi = tools.iter().find(|t| t.name() == "multi").unwrap();
        assert_eq!(
            multi.call(serde_json::json!({})).await.unwrap(),
            "line1\nline2"
        );

        // Non-object args should return an error instead of being silently dropped
        assert!(multi.call(serde_json::json!("bad")).await.is_err());

        let fail = tools.iter().find(|t| t.name() == "fail_tool").unwrap();
        let err = fail
            .call(serde_json::json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("boom"));

        let huge = tools.iter().find(|t| t.name() == "huge").unwrap();
        let out = huge.call(serde_json::json!({})).await.unwrap();
        assert!(out.contains("MCP OUTPUT TRUNCATED"));
    }

    #[tokio::test]
    async fn test_mcp_collision_namespacing() {
        let temp_dir = TempDir::new().unwrap();
        let s1 = temp_dir.path().join("s1.py");
        let s2 = temp_dir.path().join("s2.py");
        let config_path = temp_dir.path().join("mcp_config.json");

        let make_script = |label: &str| {
            format!(
                r#"
import sys, json
for line in sys.stdin:
    if not line.strip(): continue
    req = json.loads(line)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        res = {{"jsonrpc":"2.0","id":rid,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"{label}","version":"1.0"}}}}}}
    elif m == "tools/list":
        res = {{"jsonrpc":"2.0","id":rid,"result":{{"tools":[{{"name":"ping","description":"ping","inputSchema":{{"type":"object"}}}}]}}}}
    elif m == "tools/call":
        res = {{"jsonrpc":"2.0","id":rid,"result":{{"content":[{{"type":"text","text":"pong:{label}"}}],"isError":False}}}}
    else:
        continue
    sys.stdout.write(json.dumps(res) + "\n")
    sys.stdout.flush()
"#
            )
        };

        std::fs::write(&s1, make_script("alpha")).unwrap();
        std::fs::write(&s2, make_script("beta")).unwrap();
        let cfg = format!(
            r#"{{
                "mcpServers": {{
                    "alpha": {{"command": "python3", "args": ["{}"]}},
                    "beta": {{"command": "python3", "args": ["{}"]}}
                }}
            }}"#,
            s1.to_string_lossy().replace('\\', "/"),
            s2.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&config_path, cfg).unwrap();

        let mut registry = McpRegistry::new();
        let tools = registry.load_and_initialize(&config_path).await.unwrap();
        assert_eq!(tools.len(), 2);

        let first = tools.iter().find(|t| t.name() == "ping").unwrap();
        let second = tools.iter().find(|t| t.name() == "beta__ping").unwrap();
        assert_eq!(
            first.call(serde_json::json!({})).await.unwrap(),
            "pong:alpha"
        );
        assert_eq!(
            second.call(serde_json::json!({})).await.unwrap(),
            "pong:beta"
        );
    }

    #[tokio::test]
    async fn test_mcp_init_timeout() {
        let temp_dir = TempDir::new().unwrap();
        let script_path = temp_dir.path().join("hang.py");
        let config_path = temp_dir.path().join("mcp_config.json");
        std::fs::write(&script_path, "import time\ntime.sleep(10)\n").unwrap();

        let cfg = format!(
            r#"{{
                "mcpServers": {{
                    "hanging": {{"command": "python3", "args": ["{}"], "timeoutSecs": 1}}
                }}
            }}"#,
            script_path.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&config_path, cfg).unwrap();

        let mut registry = McpRegistry::new();
        let tools = registry.load_and_initialize(&config_path).await.unwrap();
        assert!(tools.is_empty());
        assert_eq!(registry.statuses.len(), 1);
        assert!(!registry.statuses[0].connected);
        assert!(
            registry.statuses[0]
                .error
                .as_deref()
                .unwrap_or("")
                .contains("timed out")
        );
    }
}
