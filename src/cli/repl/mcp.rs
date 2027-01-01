//! MCP servers of the session, restarted when their configuration changes.

use console::style;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::display::{fail, heading, note, ok};
use crate::cli::helpers::init_mcp_tools;
use crate::cli::session::by_name;
use crate::config;
use crate::core::engine::Engine;
use crate::tools::mcp::McpRegistry;

const FILE: &str = "mcp_config.json";

pub struct Servers {
    registry: McpRegistry,
    source: Source,
}

/// Which configuration was read, and its age.
#[derive(PartialEq)]
struct Source {
    path: PathBuf,
    modified: Option<SystemTime>,
}

impl Source {
    /// The project's configuration if there is one, else the user's.
    fn current() -> Self {
        let project = Path::new(FILE);
        let path = match config::get_config_dir() {
            Ok(dir) if !project.exists() => dir.join(FILE),
            _ => project.to_path_buf(),
        };
        let modified = path.metadata().and_then(|m| m.modified()).ok();
        Self { path, modified }
    }
}

impl Servers {
    pub fn new(registry: McpRegistry) -> Self {
        Self {
            registry,
            source: Source::current(),
        }
    }

    pub async fn reload_if_changed(&mut self, engine: &Engine) {
        let source = Source::current();
        if source == self.source {
            return;
        }
        println!();
        note("mcp_config.json changed: restarting the MCP servers...");
        self.source = source;
        match init_mcp_tools().await {
            Ok((registry, tools)) => {
                self.registry = registry; // ends the old servers
                let mut state = engine
                    .dynamic_registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let state = &mut *state;
                state.all_mcp_tools = by_name(tools);
                let tools = &state.all_mcp_tools;
                state.active_tools.retain(|name| tools.contains_key(name));
                state.changed = true;
                ok("MCP servers restarted.");
            }
            Err(e) => fail(&format!("Could not restart the MCP servers: {e:#}")),
        }
    }

    pub fn print(&self) {
        heading("MCP SERVERS");
        println!("  Configuration: {}", self.source.path.display());
        if self.registry.statuses.is_empty() {
            note("No MCP servers configured.");
        }
        for server in &self.registry.statuses {
            let name = style(&server.name).bold();
            if server.connected {
                let tools = match server.tool_names.len() {
                    0 => "0 tools".to_string(),
                    n => format!("{n} tool(s): {}", server.tool_names.join(", ")),
                };
                println!("  {} {name} — {tools}", style("●").green());
            } else {
                let error = server.error.as_deref().unwrap_or("disconnected");
                println!("  {} {name} — {}", style("●").red(), style(error).red());
            }
        }
    }
}
