//! # Swarm
//!
//! Lets the agent hand parts of a task to subagents that work in parallel.
//!
//! - **Planning.** The lead agent gives each subagent a complete task. A task may depend on
//!   others; it starts when they are done and receives their results.
//! - **Context.** Every subagent has its own context window and runs the same engine as the lead,
//!   with compaction and self-correction. The lead only sees a short report from each, with the
//!   full text on disk, so its own context stays small. Subagents know who else is working on what
//!   and can pass each other short notes.
//! - **Files.** Subagents that edit get their own copy of the repository. Their changes are merged
//!   as each one finishes; overlapping edits are kept aside and reported, never overwritten.
//!   Without git they share the workspace and edit one after another.

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{ApiFormat, AppConfig};
use crate::core::engine::Engine;
use crate::core::persistence::Session;
use crate::core::progress::Progress;
use crate::core::prompt::{self, Surface};
use crate::core::verify::Verifier;
use crate::tools::policy::ApprovalRequest;
use crate::tools::sandbox::SharedSandbox;
use crate::tools::scope::TurnScope;
use crate::tools::{Tool, ToolRegistry, output};

/// Appended to a request made with `/swarm` or `--swarm`.
pub const REQUEST: &str = "\n\nUse the swarm tool for this. First look around just enough to split the work well, then give each agent a complete, self-contained task. Afterwards check the combined result yourself and finish anything that is missing.";

const READ_TOOLS: [&str; 7] = [
    "read_file",
    "read_image",
    "grep",
    "glob",
    "list_dir",
    "web_search",
    "web_fetch",
];
const EDIT_TOOLS: [&str; 3] = ["bash", "write_file", "str_replace"];
/// All reports together must fit into one tool result.
const REPORTS_BYTES: usize = 12_000;
const DEPENDENCY_BYTES: usize = 3_000;
const MAX_NOTES: usize = 50;

/// `[swarm]` table in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SwarmConfig {
    /// Subagents working at the same time. Default: 4, or 2 for a local Ollama.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<usize>,
    /// Subagents in one swarm.
    pub max_agents: usize,
    /// Model calls per subagent.
    pub max_steps: usize,
    /// Model for subagents, from the active provider. Default: the active model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            max_parallel: None,
            max_agents: 12,
            max_steps: 40,
            model: None,
        }
    }
}

// ── Plan ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct Task {
    id: String,
    prompt: String,
    edits: bool,
    /// Indices of tasks that must finish first.
    needs: Vec<usize>,
}

#[derive(Debug)]
struct Plan {
    goal: String,
    tasks: Vec<Task>,
}

impl Plan {
    fn parse(args: &Value, max_agents: usize) -> Result<Self> {
        let Some(items) = args["tasks"].as_array().filter(|t| !t.is_empty()) else {
            bail!("'tasks' must be a non-empty array");
        };
        if items.len() > max_agents {
            bail!(
                "{} tasks are too many; the limit is {max_agents}. Combine some of them",
                items.len()
            );
        }
        let mut tasks = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let prompt = item.as_str().or(item["task"].as_str()).unwrap_or("").trim();
            if prompt.is_empty() {
                bail!("Task {} has no 'task' text", i + 1);
            }
            let id: String = item["id"]
                .as_str()
                .unwrap_or("")
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { '-' })
                .take(24)
                .collect();
            let id = match id.trim_matches('-') {
                "" => format!("agent-{}", i + 1),
                id => id.to_string(),
            };
            if tasks.iter().any(|t: &Task| t.id == id) {
                bail!("Two tasks have the id '{id}'");
            }
            let edits = match item["role"].as_str() {
                None | Some("edit") => true,
                Some("explore") => false,
                Some(other) => bail!("Unknown role '{other}'; use 'explore' or 'edit'"),
            };
            tasks.push(Task {
                id,
                prompt: prompt.to_string(),
                edits,
                needs: Vec::new(),
            });
        }
        // Ids were cleaned above, so look dependencies up by position in the original list.
        for (i, item) in items.iter().enumerate() {
            for name in item["depends_on"].as_array().into_iter().flatten() {
                let name = name.as_str().unwrap_or("");
                let found = items
                    .iter()
                    .position(|other| other["id"].as_str() == Some(name))
                    .or_else(|| tasks.iter().position(|t| t.id == name));
                match found {
                    Some(j) if j != i => tasks[i].needs.push(j),
                    _ => bail!("Task '{}' depends on unknown task '{name}'", tasks[i].id),
                }
            }
        }
        let plan = Self {
            goal: args["goal"].as_str().unwrap_or("").trim().to_string(),
            tasks,
        };
        if let Some(stuck) = plan.cycle() {
            bail!(
                "Tasks depend on each other in a circle: {}",
                stuck.join(", ")
            );
        }
        Ok(plan)
    }

    /// Tasks that could never start.
    fn cycle(&self) -> Option<Vec<&str>> {
        let mut done = vec![false; self.tasks.len()];
        loop {
            let ready = (0..self.tasks.len())
                .find(|&i| !done[i] && self.tasks[i].needs.iter().all(|&n| done[n]));
            match ready {
                Some(i) => done[i] = true,
                None => break,
            }
        }
        let stuck: Vec<&str> = (0..self.tasks.len())
            .filter(|&i| !done[i])
            .map(|i| self.tasks[i].id.as_str())
            .collect();
        (!stuck.is_empty()).then_some(stuck)
    }

    fn describe(&self) -> String {
        let mut lines = Vec::new();
        for task in &self.tasks {
            let role = if task.edits { "edit" } else { "read only" };
            let needs: Vec<&str> = task
                .needs
                .iter()
                .map(|&n| self.tasks[n].id.as_str())
                .collect();
            let after = if needs.is_empty() {
                String::new()
            } else {
                format!(", after {}", needs.join(" and "))
            };
            lines.push(format!("{} ({role}{after})", task.id));
            lines.push(format!("  {}", output::preview(&task.prompt, 300)));
        }
        lines.join("\n")
    }
}

// ── Shared state ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum State {
    Waiting,
    Running(String),
    Finished(Report),
}

#[derive(Debug, Clone, PartialEq)]
struct Report {
    succeeded: bool,
    text: String,
    changed: Vec<String>,
    steps: usize,
    seconds: u64,
}

impl Report {
    fn failure(text: String) -> Self {
        Self {
            succeeded: false,
            text,
            changed: Vec::new(),
            steps: 0,
            seconds: 0,
        }
    }
}

/// What the agents of one swarm know about each other.
struct Board {
    states: Mutex<Vec<State>>,
    /// `(author, text)`
    notes: Mutex<Vec<(usize, String)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Swarm {
    plan: Plan,
    board: Board,
    config: AppConfig,
    sandbox: SharedSandbox,
    scope: Arc<TurnScope>,
    /// Lets one agent at a time edit when they share the workspace.
    shared_edits: tokio::sync::Mutex<()>,
}

impl Swarm {
    fn set(&self, agent: usize, state: State) {
        lock(&self.board.states)[agent] = state;
        self.show_status();
    }

    fn show_status(&self) {
        let states = lock(&self.board.states);
        let done = states
            .iter()
            .filter(|s| matches!(s, State::Finished(_)))
            .count();
        let running: Vec<String> = states
            .iter()
            .zip(&self.plan.tasks)
            .filter_map(|(state, task)| match state {
                State::Running(what) => Some(format!("{}: {}", task.id, output::preview(what, 40))),
                _ => None,
            })
            .collect();
        self.scope.status(&format!(
            "Swarm {done}/{} · {}",
            states.len(),
            running.join(" · ")
        ));
    }

    /// Notes by other agents from position `seen` on.
    fn notes_for(&self, agent: usize, seen: &mut usize) -> Option<String> {
        let notes = lock(&self.board.notes);
        let new: Vec<String> = notes[*seen..]
            .iter()
            .filter(|(author, _)| *author != agent)
            .map(|(author, text)| format!("- {}: {text}", self.plan.tasks[*author].id))
            .collect();
        *seen = notes.len();
        (!new.is_empty()).then(|| new.join("\n"))
    }

    fn briefing(&self, agent: usize) -> String {
        let task = &self.plan.tasks[agent];
        let states = lock(&self.board.states).clone();
        let mut out = String::from("<swarm>\n");
        if !self.plan.goal.is_empty() {
            out.push_str(&format!("Overall goal: {}\n", self.plan.goal));
        }
        out.push_str(&format!("You are agent '{}'.", task.id));
        if self.plan.tasks.len() > 1 {
            out.push_str(" The other agents, whose work you must not repeat:\n");
        }
        for (i, other) in self.plan.tasks.iter().enumerate() {
            if i == agent {
                continue;
            }
            let state = match &states[i] {
                State::Waiting => "waiting",
                State::Running(_) => "working",
                State::Finished(r) if r.succeeded => "done",
                State::Finished(_) => "failed",
            };
            let first = other.prompt.lines().next().unwrap_or("");
            let first = output::preview(first, 160);
            out.push_str(&format!("- {} ({state}): {first}\n", other.id));
        }
        for &need in &task.needs {
            if let State::Finished(report) = &states[need] {
                out.push_str(&format!(
                    "\nResult of '{}', which you build on:\n{}\n",
                    self.plan.tasks[need].id,
                    output::fit_within(report.text.clone(), "RESULT", DEPENDENCY_BYTES)
                ));
            }
        }
        out.push_str("</swarm>\n\nYour task:\n");
        out.push_str(&task.prompt);
        out
    }

    async fn run_agent(self: Arc<Self>, agent: usize) -> Report {
        let task = &self.plan.tasks[agent];
        self.set(agent, State::Running("starting".into()));
        let first = task.prompt.lines().next().unwrap_or("");
        self.scope
            .line(&format!("  ◆ {}: {}", task.id, output::preview(first, 90)));

        let started = Instant::now();
        let mut report = match self.work(agent).await {
            Ok(report) => report,
            Err(e) => Report::failure(format!("{e:#}")),
        };
        report.seconds = started.elapsed().as_secs();
        let line = if report.succeeded {
            let files = match report.changed.len() {
                0 => String::new(),
                n => format!(" · {n} file(s) changed"),
            };
            format!(
                "  ✔ {} finished in {}s · {} steps{files}",
                task.id, report.seconds, report.steps
            )
        } else {
            let reason = report.text.lines().next().unwrap_or("");
            format!("  ✘ {} failed: {}", task.id, output::preview(reason, 120))
        };
        self.scope.line(&line);
        report
    }

    async fn work(self: &Arc<Self>, agent: usize) -> Result<Report> {
        let task = &self.plan.tasks[agent];
        let fork = if task.edits {
            self.sandbox.fork().await?
        } else {
            None
        };
        let _turn = if task.edits && fork.is_none() {
            Some(self.shared_edits.lock().await)
        } else {
            None
        };
        let sandbox = fork.as_ref().unwrap_or(&self.sandbox).clone();

        let mut engine = self.engine(agent, &sandbox, fork.is_some()).await?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = self.clone();
        tokio::spawn(async move {
            while let Some(progress) = rx.recv().await {
                if let Progress::Status(activity) = progress {
                    watcher.set(agent, State::Running(activity));
                }
            }
        });

        let system_prompt = self.system_prompt(&sandbox);
        let briefing = self.briefing(agent);
        let result = engine.run_turn(&system_prompt, &briefing, Some(tx)).await;

        let mut report = Report {
            succeeded: result.is_ok(),
            text: result.unwrap_or_else(|e| format!("{e:#}")),
            changed: engine.last_turn.changed.clone(),
            steps: engine.last_turn.steps,
            seconds: 0,
        };
        if let Some(fork) = &fork {
            let merge = self.sandbox.merge(fork, report.succeeded).await?;
            report.changed = merge.applied;
            if let Some((branch, _)) = &merge.kept {
                let note = if merge.conflicts.is_empty() {
                    format!(
                        "Its unfinished changes were not merged. They are on git branch {branch}."
                    )
                } else {
                    format!(
                        "NOT MERGED because another agent changed the same lines: {}. Combine them yourself: `git show {branch}:<path>` prints this agent's version.",
                        merge.conflicts.join(", ")
                    )
                };
                report.text = format!("{}\n\n[{note}]", report.text);
            }
        }
        if !report.changed.is_empty() {
            let changed = report.changed.clone();
            self.scope.delegate(|d| d.changed.extend(changed));
        }
        Ok(report)
    }

    fn system_prompt(&self, sandbox: &SharedSandbox) -> String {
        prompt::build(Surface::Agent, sandbox.get_mode(), sandbox.original_dir())
    }

    async fn engine(
        self: &Arc<Self>,
        agent: usize,
        sandbox: &SharedSandbox,
        isolated: bool,
    ) -> Result<Engine> {
        let task = &self.plan.tasks[agent];
        let available = crate::cli::helpers::build_tool_registry(
            sandbox.clone(),
            crate::config::get_data_dir()?.join("skills"),
            self.config.clone(),
        );
        let mut tools = ToolRegistry::new();
        let editing: &[&str] = if task.edits { &EDIT_TOOLS } else { &[] };
        for name in READ_TOOLS.iter().chain(editing) {
            let Some(tool) = available.get(name) else {
                continue;
            };
            if isolated && matches!(*name, "write_file" | "str_replace") {
                tools.register(IsolatedEdit(tool));
            } else {
                tools.register_arc(tool);
            }
        }
        if self.plan.tasks.len() > 1 {
            tools.register(ShareNote {
                swarm: self.clone(),
                agent,
            });
        }

        let context = crate::cli::helpers::build_context(
            &self.config,
            &self.system_prompt(sandbox),
            &tools.descriptors(),
            &crate::model::registry::build_lookup_client(),
        )
        .await;
        let mut engine = Engine::new(
            crate::cli::helpers::build_model(&self.config),
            context,
            tools,
            Session::for_agent(&task.id)?,
            HashMap::new(),
            Arc::default(),
        )
        .with_headless(true)
        .with_max_iterations(self.config.swarm.max_steps);
        engine.agent = Some(task.id.clone());
        engine.parent = Some(self.scope.clone());
        engine.run_tests = false; // the combined result is tested instead
        if task.edits {
            engine.verifier = Some(Verifier::new(sandbox.clone(), self.config.verify.clone()));
        }
        let swarm = self.clone();
        let mut seen = 0;
        engine.inbox = Some(Box::new(move || {
            let notes = swarm.notes_for(agent, &mut seen)?;
            Some(format!("Notes from other agents:\n{notes}"))
        }));
        Ok(engine)
    }
}

/// Edits in an agent's own copy need no approval of their own: the user approved the swarm, and
/// `/undo` reverts the merged result. Deny rules still apply.
struct IsolatedEdit(Arc<dyn Tool>);

#[async_trait]
impl Tool for IsolatedEdit {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn description(&self) -> &str {
        self.0.description()
    }
    fn parameters_schema(&self) -> Value {
        self.0.parameters_schema()
    }
    fn requires_confirmation(&self) -> bool {
        true // keeps edits in order
    }
    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        self.0.approval(args).await?; // validates the arguments
        Ok(None)
    }
    fn timeout(&self, args: &Value) -> Duration {
        self.0.timeout(args)
    }
    async fn call(&self, args: Value) -> Result<String> {
        self.0.call(args).await
    }
}

struct ShareNote {
    swarm: Arc<Swarm>,
    agent: usize,
}

#[async_trait]
impl Tool for ShareNote {
    fn name(&self) -> &str {
        "share_note"
    }
    fn description(&self) -> &str {
        "Tell the other agents something they need to know now, such as a name or interface you settled on or a problem that affects them. Keep it to one or two sentences. Not for progress updates."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "note": { "type": "string" } },
            "required": ["note"]
        })
    }
    async fn call(&self, args: Value) -> Result<String> {
        let note = args["note"].as_str().unwrap_or("").trim();
        if note.is_empty() {
            bail!("'note' is required");
        }
        let note = output::preview(&note.replace('\n', " "), 500);
        let mut notes = lock(&self.swarm.board.notes);
        if notes.len() >= MAX_NOTES {
            bail!("The swarm has shared enough notes; continue with your task");
        }
        notes.push((self.agent, note.clone()));
        let id = &self.swarm.plan.tasks[self.agent].id;
        self.swarm
            .scope
            .line(&format!("  ✎ {id}: {}", output::preview(&note, 120)));
        Ok("Shared with the other agents.".to_string())
    }
}

// ── Tool ─────────────────────────────────────────────────────────────────────

pub struct SwarmTool {
    config: AppConfig,
    sandbox: SharedSandbox,
}

impl SwarmTool {
    pub fn new(config: AppConfig, sandbox: SharedSandbox) -> Self {
        Self { config, sandbox }
    }

    fn max_parallel(&self) -> usize {
        let is_local = self
            .config
            .get_active_provider()
            .is_ok_and(|p| p.api_format == ApiFormat::OllamaNative);
        let default = if is_local { 2 } else { 4 };
        self.config.swarm.max_parallel.unwrap_or(default).max(1)
    }
}

#[async_trait]
impl Tool for SwarmTool {
    fn name(&self) -> &str {
        "swarm"
    }

    fn description(&self) -> &str {
        "Hand independent parts of a large task to subagents that work in parallel, each with its own context, and get a short report from each. Useful for work on separate modules, or for searching a large codebase without filling your own context. Agents know nothing of this conversation: each task must say what to do, which files matter and what to report. Agents that edit work on their own copy and their changes are merged automatically, so give them different files where possible. Do small or tightly coupled work yourself."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": {
                    "type": "string",
                    "description": "Context every agent needs: the overall goal, constraints and shared decisions such as interfaces"
                },
                "tasks": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string", "description": "Short unique name, e.g. 'parser'" },
                            "task": { "type": "string", "description": "Complete instructions for this agent" },
                            "role": {
                                "type": "string",
                                "enum": ["explore", "edit"],
                                "description": "explore: may only read and search. edit (default): may also change files and run commands"
                            },
                            "depends_on": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Ids of tasks that must finish first; this agent sees their changes and results"
                            }
                        },
                        "required": ["id", "task"]
                    }
                }
            },
            "required": ["goal", "tasks"]
        })
    }

    fn requires_confirmation(&self) -> bool {
        true
    }

    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        let plan = Plan::parse(args, self.config.swarm.max_agents)?;
        let editors = plan.tasks.iter().filter(|t| t.edits).count();
        if editors == 0 {
            return Ok(None);
        }
        Ok(Some(ApprovalRequest {
            summary: format!(
                "Start {} agent(s), {editors} of which may edit files. In a git repository each edits its own copy and the changes are merged without asking again (/undo reverts them). Shell commands still ask.",
                plan.tasks.len()
            ),
            details: Some(plan.describe()),
        }))
    }

    fn timeout(&self, _args: &Value) -> Duration {
        Duration::from_secs(4 * 3600) // every agent has a step limit
    }

    async fn call(&self, args: Value) -> Result<String> {
        let plan = Plan::parse(&args, self.config.swarm.max_agents)?;
        let count = plan.tasks.len();

        let mut config = self.config.clone();
        if let Some(model) = config.swarm.model.clone() {
            config.active_model = model;
            config.context_window_override = None;
        }
        // Look the window up once instead of once per agent.
        let client = crate::model::registry::build_lookup_client();
        config.context_window_override =
            Some(crate::model::registry::resolve_context_window(&config, &client).await);

        let swarm = Arc::new(Swarm {
            board: Board {
                states: Mutex::new(vec![State::Waiting; count]),
                notes: Mutex::default(),
            },
            plan,
            config,
            sandbox: self.sandbox.clone(),
            scope: TurnScope::current(),
            shared_edits: tokio::sync::Mutex::default(),
        });

        // Dropping the set (Ctrl+C) stops all agents and whatever they are running.
        let mut running = tokio::task::JoinSet::new();
        let mut agent_of = HashMap::new();
        loop {
            for agent in 0..count {
                if running.len() >= self.max_parallel() {
                    break;
                }
                match swarm.readiness(agent) {
                    Readiness::Ready => {
                        swarm.set(agent, State::Running("starting".into()));
                        let handle = running.spawn(swarm.clone().run_agent(agent));
                        agent_of.insert(handle.id(), agent);
                    }
                    Readiness::Blocked(by) => {
                        let id = &swarm.plan.tasks[agent].id;
                        swarm
                            .scope
                            .line(&format!("  ✘ {id} skipped: '{by}' failed"));
                        let report =
                            Report::failure(format!("Not started, because '{by}' failed."));
                        swarm.set(agent, State::Finished(report));
                    }
                    Readiness::NotYet => {}
                }
            }
            if running.is_empty() {
                // Skipping one task can block tasks earlier in the list.
                if lock(&swarm.board.states).contains(&State::Waiting) {
                    continue;
                }
                break;
            }
            let (id, report) = match running.join_next_with_id().await {
                Some(Ok((id, report))) => (id, report),
                Some(Err(e)) => (e.id(), Report::failure(format!("The agent crashed: {e}"))),
                None => break,
            };
            swarm.set(agent_of[&id], State::Finished(report));
        }
        Ok(swarm.summary())
    }
}

enum Readiness {
    Ready,
    NotYet,
    /// A task this one depends on did not succeed.
    Blocked(String),
}

impl Swarm {
    fn readiness(&self, agent: usize) -> Readiness {
        let states = lock(&self.board.states);
        if states[agent] != State::Waiting {
            return Readiness::NotYet;
        }
        let mut ready = true;
        for &need in &self.plan.tasks[agent].needs {
            match &states[need] {
                State::Finished(r) if r.succeeded => {}
                State::Finished(_) => {
                    return Readiness::Blocked(self.plan.tasks[need].id.clone());
                }
                _ => ready = false,
            }
        }
        if ready {
            Readiness::Ready
        } else {
            Readiness::NotYet
        }
    }

    /// What the lead agent gets to see.
    fn summary(&self) -> String {
        let states = lock(&self.board.states);
        let reports: Vec<&Report> = states
            .iter()
            .filter_map(|s| match s {
                State::Finished(report) => Some(report),
                _ => None,
            })
            .collect();
        let succeeded = reports.iter().filter(|r| r.succeeded).count();
        let budget = (REPORTS_BYTES / reports.len().max(1)).clamp(1_000, 5_000);
        let mut out = format!("{succeeded} of {} agents succeeded.\n", reports.len());
        for (task, report) in self.plan.tasks.iter().zip(&reports) {
            let status = if report.succeeded { "done" } else { "FAILED" };
            out.push_str(&format!("\n## {} ({status})\n", task.id));
            if !report.changed.is_empty() {
                out.push_str(&format!("Changed: {}\n", report.changed.join(", ")));
            }
            let text = output::fit_within(report.text.trim().to_string(), "REPORT", budget);
            out.push_str(&text);
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tasks: Value) -> Result<Plan> {
        Plan::parse(&json!({"goal": "g", "tasks": tasks}), 4)
    }

    #[test]
    fn plans_are_validated() {
        let plan = parse(json!([
            {"id": "ui part", "task": "b", "depends_on": ["api"]},
            {"id": "api", "task": "a", "role": "explore"},
            "just text"
        ]))
        .unwrap();
        assert_eq!(plan.tasks[0].id, "ui-part");
        assert_eq!(plan.tasks[0].needs, [1]);
        assert!(plan.tasks[0].edits && !plan.tasks[1].edits);
        assert_eq!(plan.tasks[2].id, "agent-3");
        assert!(plan.describe().contains("ui-part (edit, after api)"));

        let error = |tasks| parse(tasks).unwrap_err().to_string();
        assert!(error(json!([])).contains("non-empty"));
        assert!(error(json!([{"id": "a"}])).contains("no 'task'"));
        assert!(error(json!([{"id": "a", "task": "x", "depends_on": ["b"]}])).contains("unknown"));
        assert!(error(json!([{"id": "a", "task": "x"}, {"id": "a", "task": "y"}])).contains("Two"));
        assert!(error(json!(["1", "2", "3", "4", "5"])).contains("limit is 4"));
        let circle = json!([
            {"id": "a", "task": "x", "depends_on": ["b"]},
            {"id": "b", "task": "y", "depends_on": ["a"]}
        ]);
        assert!(error(circle).contains("circle: a, b"));
    }

    #[tokio::test]
    async fn reading_swarms_need_no_approval() {
        let tool = SwarmTool::new(
            AppConfig::default(),
            SharedSandbox::new(crate::tools::sandbox::SandboxMode::Local),
        );
        let args = |role| json!({"goal": "g", "tasks": [{"id": "a", "task": "x", "role": role}]});
        assert!(tool.approval(&args("explore")).await.unwrap().is_none());
        assert!(tool.approval(&args("edit")).await.unwrap().is_some());
    }
}
