//! What the interactive terminal and `helix run` set up in the same way.

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::helpers::{build_context, build_model, build_tool_registry, init_mcp_tools};
use crate::config::{self, AppConfig};
use crate::core::engine::Engine;
use crate::core::persistence::Session;
use crate::core::prompt::{self, Surface};
use crate::core::verify::Verifier;
use crate::memory::HelixMemoryEngine;
use crate::memory::skills::SkillRegistry;
use crate::tools::loader::{
    ListAvailableToolsAndSkillsTool, LoadToolOrSkillTool, UnloadToolOrSkillTool,
};
use crate::tools::mcp::{McpRegistry, McpWrappedTool};
use crate::tools::sandbox::SharedSandbox;
use crate::tools::{DynamicRegistryState, Tool};

pub struct Prepared {
    pub engine: Engine,
    pub sandbox: SharedSandbox,
    pub system_prompt: String,
    pub workspace: PathBuf,
    /// Separate from the client for the model, which has other timeouts.
    pub lookup_client: reqwest::Client,
    /// The MCP servers run for as long as this exists.
    pub mcp: McpRegistry,
    pub skills: Vec<String>,
    pub mcp_tools: Vec<String>,
}

pub async fn prepare(
    config: &AppConfig,
    surface: Surface,
    session: Session,
    with_memory: bool,
) -> Result<Prepared> {
    let data_dir = config::get_data_dir()?;
    let workspace = std::env::current_dir()?;
    let sandbox = SharedSandbox::new(config.sandbox_mode);
    let all_skills = SkillRegistry::new(data_dir.join("skills"))?.load();
    let (mcp, found) = init_mcp_tools().await?;
    let all_mcp_tools = by_name(found);

    let mut skills: Vec<String> = all_skills.keys().cloned().collect();
    let mut mcp_tools: Vec<String> = all_mcp_tools.keys().cloned().collect();
    skills.sort();
    mcp_tools.sort();

    // The model loads MCP tools and skills when it needs them.
    let available = Arc::new(Mutex::new(DynamicRegistryState {
        all_mcp_tools,
        all_skills,
        active_tools: HashSet::new(),
        active_skills: HashSet::new(),
        changed: false,
    }));
    let mut tools = build_tool_registry(sandbox.clone(), data_dir.join("skills"), config.clone());
    tools.register(ListAvailableToolsAndSkillsTool::new(available.clone()));
    tools.register(LoadToolOrSkillTool::new(available.clone()));
    tools.register(UnloadToolOrSkillTool::new(available.clone()));
    let core_tools = tools.tools.clone();

    let system_prompt = prompt::build(surface, config.sandbox_mode, &workspace);
    let lookup_client = crate::model::registry::build_lookup_client();
    let context = build_context(config, &system_prompt, &tools.descriptors(), &lookup_client).await;

    let mut engine = Engine::new(
        build_model(config),
        context,
        tools,
        session,
        core_tools,
        available,
    );
    engine.verifier = Some(Verifier::new(sandbox.clone(), config.verify.clone()));
    if with_memory {
        // Without memory everything else still works.
        engine.memory = HelixMemoryEngine::new(&data_dir.join("memory"))
            .inspect_err(|e| eprintln!("⚠️  Semantic memory is off for this session: {e:#}"))
            .ok();
    }
    Ok(Prepared {
        engine,
        sandbox,
        system_prompt,
        workspace,
        lookup_client,
        mcp,
        skills,
        mcp_tools,
    })
}

pub fn by_name(tools: Vec<McpWrappedTool>) -> HashMap<String, Arc<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| (tool.name.clone(), Arc::new(tool) as Arc<dyn Tool>))
        .collect()
}
