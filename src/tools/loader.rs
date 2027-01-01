//! Tools with which the model finds and loads MCP tools and skills, so that their descriptions
//! take up context only when they are needed.

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::tools::Tool;

// Dynamic Loader Tools
// ──────────────────────────────────────────────

pub struct ListAvailableToolsAndSkillsTool {
    state: crate::tools::SharedRegistryState,
}

impl ListAvailableToolsAndSkillsTool {
    pub fn new(state: crate::tools::SharedRegistryState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Tool for ListAvailableToolsAndSkillsTool {
    fn name(&self) -> &str {
        "list_available_tools_and_skills"
    }

    fn description(&self) -> &str {
        "List all available offline tools (e.g. MCP servers) and domain-specific skills (instructions/guidelines) that are in the registry but not currently active in the session context. You can load any of these tools/skills using the 'load_tool_or_skill' tool when needed, and you MUST unload them using the 'unload_tool_or_skill' tool once the target has been achieved to keep your context window clean."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn call(&self, _args: Value) -> Result<String> {
        let state = self.state.lock().unwrap();
        let mut output = String::new();
        output.push_str("--- AVAILABLE REGISTERED MCP TOOLS ---\n");
        if state.all_mcp_tools.is_empty() {
            output.push_str("  (None registered)\n");
        } else {
            for (name, tool) in &state.all_mcp_tools {
                let status = if state.active_tools.contains(name) {
                    "[ACTIVE]"
                } else {
                    "[UNLOADED]"
                };
                output.push_str(&format!(
                    "  - {} {}: {}\n",
                    name,
                    status,
                    tool.description()
                ));
            }
        }

        output.push_str("\n--- AVAILABLE DOMAIN-SPECIFIC SKILLS ---\n");
        if state.all_skills.is_empty() {
            output.push_str("  (None registered)\n");
        } else {
            for name in state.all_skills.keys() {
                let status = if state.active_skills.contains(name) {
                    "[ACTIVE]"
                } else {
                    "[UNLOADED]"
                };
                output.push_str(&format!("  - {} {}\n", name, status));
            }
        }

        output.push_str("\nNote: You can load any tool or skill into your context using 'load_tool_or_skill'. When you are done with the task, unload them using 'unload_tool_or_skill' to keep the context clean.");
        Ok(output)
    }
}

pub struct LoadToolOrSkillTool {
    state: crate::tools::SharedRegistryState,
}

impl LoadToolOrSkillTool {
    pub fn new(state: crate::tools::SharedRegistryState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Tool for LoadToolOrSkillTool {
    fn name(&self) -> &str {
        "load_tool_or_skill"
    }

    fn description(&self) -> &str {
        "Load a registered tool (e.g. MCP wrapper) or skill (domain instructions) into your active context so you can use it. Returns confirmation."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The exact name of the tool or skill to load" },
                "kind": { "type": "string", "enum": ["tool", "skill"], "description": "The type of registry item being loaded" }
            },
            "required": ["name", "kind"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let name = args["name"]
            .as_str()
            .context("'name' is required")?
            .trim()
            .to_string();
        let kind = args["kind"].as_str().context("'kind' is required")?.trim();

        let mut state = self.state.lock().unwrap();
        match kind {
            "tool" => {
                if !state.all_mcp_tools.contains_key(&name) {
                    anyhow::bail!("MCP tool '{}' not found in registry.", name);
                }
                if state.active_tools.insert(name.clone()) {
                    state.changed = true;
                    Ok(format!(
                        "Successfully loaded MCP tool '{}' into session context.",
                        name
                    ))
                } else {
                    Ok(format!("MCP tool '{}' is already loaded.", name))
                }
            }
            "skill" => {
                if !state.all_skills.contains_key(&name) {
                    anyhow::bail!("Skill '{}' not found in registry.", name);
                }
                if state.active_skills.insert(name.clone()) {
                    state.changed = true;
                    Ok(format!(
                        "Successfully loaded skill '{}' into session context.",
                        name
                    ))
                } else {
                    Ok(format!("Skill '{}' is already loaded.", name))
                }
            }
            _ => anyhow::bail!("Invalid kind '{}'. Must be 'tool' or 'skill'.", kind),
        }
    }
}

pub struct UnloadToolOrSkillTool {
    state: crate::tools::SharedRegistryState,
}

impl UnloadToolOrSkillTool {
    pub fn new(state: crate::tools::SharedRegistryState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Tool for UnloadToolOrSkillTool {
    fn name(&self) -> &str {
        "unload_tool_or_skill"
    }

    fn description(&self) -> &str {
        "Unload a tool or skill from your active context once you have achieved the target for it. This cleans your prompt context window."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The name of the tool or skill to unload" },
                "kind": { "type": "string", "enum": ["tool", "skill"], "description": "The type of registry item being unloaded" }
            },
            "required": ["name", "kind"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let name = args["name"]
            .as_str()
            .context("'name' is required")?
            .trim()
            .to_string();
        let kind = args["kind"].as_str().context("'kind' is required")?.trim();

        let mut state = self.state.lock().unwrap();
        match kind {
            "tool" => {
                if state.active_tools.remove(&name) {
                    state.changed = true;
                    Ok(format!(
                        "Successfully unloaded MCP tool '{}' from session context.",
                        name
                    ))
                } else {
                    Ok(format!("MCP tool '{}' was not loaded.", name))
                }
            }
            "skill" => {
                if state.active_skills.remove(&name) {
                    state.changed = true;
                    Ok(format!(
                        "Successfully unloaded skill '{}' from session context.",
                        name
                    ))
                } else {
                    Ok(format!("Skill '{}' was not loaded.", name))
                }
            }
            _ => anyhow::bail!("Invalid kind '{}'. Must be 'tool' or 'skill'.", kind),
        }
    }
}
