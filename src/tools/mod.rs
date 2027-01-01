//! # Extensible Tooling & Sandboxing Subsystem
//!
//! This module provides the central [`Tool`] trait, the [`ToolRegistry`] for registering
//! and dispatching tools, and integration frameworks for sandboxed runtimes (Docker/WASM)
//! and Model Context Protocol (MCP) servers.
//!
//! ## Modules
//!
//! - [`builtins`]: Default system tools (file I/O, search, commands).
//! - [`confine`]: Keeps shell commands from writing outside the workspace (Linux).
//! - [`mcp`]: Client subsystem for spawning and interacting with external MCP stdio servers.
//! - [`policy`]: Decides whether a call may run (deny/allow rules, approval prompts).
//! - [`scope`]: How a running tool reports progress, tokens and changed files to its turn.
//! - [`search`]: `grep` and `glob` over the workspace.
//! - [`swarm`]: Subagents that work in parallel, each with its own context and copy of the files.
//! - [`process`]: Runs shell commands that can always be stopped.
//! - [`sandbox`]: Runtime environments to execute commands safely in isolated containers or WASM runtimes.

pub mod builtins;
pub mod confine;
pub mod loader;
pub mod mcp;
pub mod monty;
pub mod output;
pub mod policy;
pub mod process;
pub mod sandbox;
pub mod scope;
pub mod search;
pub mod swarm;
pub mod web;
pub(crate) mod worktree;

#[cfg(test)]
pub(crate) use worktree::tests::repo as worktree_test_repo;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use policy::{ApprovalRequest, Decision};

/// How a tool call ended. Never inferred from the text of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Ok,
    Error,
    Timeout,
    /// Consent was needed and not given. The turn stops.
    Denied,
    /// The user declined and said what to do instead.
    Redirected,
    /// Forbidden by a deny rule. The model may try something else.
    Blocked,
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub status: ToolStatus,
    pub text: String,
}

impl ToolOutcome {
    fn new(status: ToolStatus, text: impl Into<String>) -> Self {
        Self {
            status,
            text: text.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// All tools must implement this trait.
/// `async fn call` is object-safe via `async_trait`.
/// Tools that modify the system should set `requires_confirmation` to `true`.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;

    /// If `true`, the engine serialises this tool's dispatch and prompts the user
    /// for confirmation before running. Defaults to `false` (read-only / safe).
    fn requires_confirmation(&self) -> bool {
        false
    }

    /// What to show the user before running. `None` means the call is read-only.
    /// Override to describe the effect precisely, e.g. with a diff. An error here is reported
    /// to the model without bothering the user.
    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        Ok(self.requires_confirmation().then(|| ApprovalRequest {
            summary: format!("Call tool '{}'", self.name()),
            details: serde_json::to_string_pretty(args).ok(),
        }))
    }

    /// Time limit for one call, not counting time spent waiting for approval.
    fn timeout(&self, _args: &Value) -> Duration {
        Duration::from_secs(300)
    }

    /// Run the tool. This does **not** ask for approval; go through
    /// [`ToolRegistry::dispatch`] for that.
    async fn call(&self, args: Value) -> Result<String>;
}

/// Central registry for all available tools.
/// Uses `Arc<dyn Tool>` so individual tools can be cloned into
/// parallel `tokio::spawn` tasks without copying.
#[derive(Clone)]
pub struct ToolRegistry {
    pub tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
        }
    }

    pub fn register(&mut self, tool: impl Tool + 'static) {
        let t: Arc<dyn Tool> = Arc::new(tool);
        self.tools.insert(t.name().to_string(), t);
    }

    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut descs: Vec<ToolDescriptor> = self
            .tools
            .values()
            .map(|t| ToolDescriptor {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters_schema(),
            })
            .collect();
        // Stable ordering so the LLM sees tools in the same order every call
        descs.sort_by(|a, b| a.name.cmp(&b.name));
        descs
    }

    /// Get a cloneable `Arc` handle to a tool for parallel dispatch.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Run a tool call: policy and approval first, then execution under a time limit.
    /// The only path by which the agent and its subagents run tools.
    pub async fn dispatch(&self, name: &str, args: Value) -> ToolOutcome {
        let Some(tool) = self.get(name) else {
            let mut known: Vec<&str> = self.tools.keys().map(String::as_str).collect();
            known.sort_unstable();
            return ToolOutcome::new(
                ToolStatus::Error,
                format!(
                    "Error: tool '{name}' not found. Available tools: {}",
                    known.join(", ")
                ),
            );
        };
        let error = |e: anyhow::Error| {
            ToolOutcome::new(ToolStatus::Error, format!("Error in tool '{name}': {e:#}"))
        };

        let request = match tool.approval(&args).await {
            Ok(request) => request,
            Err(e) => return error(e),
        };
        match policy::authorize(name, &args, request.as_ref()) {
            Ok(Decision::Allow) => {}
            Ok(Decision::DeniedByUser) => {
                return ToolOutcome::new(
                    ToolStatus::Denied,
                    format!("The user denied '{name}'. It did not run."),
                );
            }
            Ok(Decision::Redirected(instead)) => {
                return ToolOutcome::new(
                    ToolStatus::Redirected,
                    format!("It did not run. The user declined and wants this instead: {instead}"),
                );
            }
            Ok(Decision::NoTerminal) => {
                return ToolOutcome::new(
                    ToolStatus::Denied,
                    format!(
                        "'{name}' needs approval but there is no terminal to ask on, so it did not run. Pass --yes to approve all tools, or add an allow rule under [permissions] in config.toml"
                    ),
                );
            }
            Ok(Decision::Blocked(rule)) => {
                return ToolOutcome::new(
                    ToolStatus::Blocked,
                    format!(
                        "Blocked by the user's deny rule '{rule}'. Do not try to work around it."
                    ),
                );
            }
            Err(e) => return error(e),
        }

        let limit = tool.timeout(&args);
        match tokio::time::timeout(limit, tool.call(args)).await {
            Ok(Ok(text)) => ToolOutcome::new(ToolStatus::Ok, text),
            Ok(Err(e)) => error(e),
            Err(_) => ToolOutcome::new(
                ToolStatus::Timeout,
                format!(
                    "Error in tool '{name}': timed out after {}s",
                    limit.as_secs()
                ),
            ),
        }
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub struct DynamicRegistryState {
    pub all_mcp_tools: HashMap<String, Arc<dyn Tool>>,
    pub all_skills: HashMap<String, String>, // name -> content
    pub active_tools: std::collections::HashSet<String>,
    pub active_skills: std::collections::HashSet<String>,
    pub changed: bool,
}

pub type SharedRegistryState = Arc<std::sync::Mutex<DynamicRegistryState>>;
