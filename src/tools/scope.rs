//! What a running tool may tell the turn that started it.
//!
//! The engine runs every tool call inside a [`TurnScope`]. Tools that take long or delegate work
//! use it to show progress and to report tokens and changed files, none of which
//! belong in the text that goes to the model.

use crate::core::progress::{Progress, ProgressSender};
use crate::model::TokenUsage;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Work a tool did beyond returning text.
#[derive(Debug, Clone, Default)]
pub struct Delegated {
    pub usage: TokenUsage,
    /// Files other agents changed, relative to the repository.
    pub changed: Vec<String>,
}

#[derive(Default)]
pub struct TurnScope {
    /// Progress messages for the display. `None` when nobody is watching.
    tx: Mutex<Option<ProgressSender>>,
    /// Name of the subagent this turn belongs to.
    agent: Option<String>,
    delegated: Mutex<Delegated>,
}

tokio::task_local! {
    static CURRENT: Arc<TurnScope>;
}

impl TurnScope {
    pub fn new(tx: Option<ProgressSender>, agent: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            tx: Mutex::new(tx),
            agent,
            delegated: Mutex::default(),
        })
    }

    /// The scope of the tool call being executed; an empty one outside a turn.
    pub fn current() -> Arc<Self> {
        CURRENT.try_with(Arc::clone).unwrap_or_default()
    }

    pub async fn run<T>(self: Arc<Self>, future: impl Future<Output = T>) -> T {
        CURRENT.scope(self, future).await
    }

    /// Replace the text next to the spinner.
    pub fn status(&self, text: &str) {
        self.send(Progress::Status(text.to_string()));
    }

    /// Print a line above the spinner.
    pub fn line(&self, text: &str) {
        self.send(Progress::Note(text.to_string()));
    }

    fn send(&self, progress: Progress) {
        if let Some(tx) = &*self.tx.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = tx.send(progress);
        }
    }

    /// End of the turn. The display finishes once nobody can send to it any more.
    pub fn close(&self) {
        *self.tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    pub fn delegate(&self, update: impl FnOnce(&mut Delegated)) {
        update(&mut self.delegated.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn delegated(&self) -> Delegated {
        self.delegated
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Set while a prompt owns the terminal, so that the live display stays quiet.
static PROMPTING: AtomicBool = AtomicBool::new(false);

pub fn is_prompting() -> bool {
    PROMPTING.load(Ordering::SeqCst)
}

/// Holds the live display back until dropped.
pub struct PromptGuard(());

impl PromptGuard {
    pub fn new() -> Self {
        use std::io::Write;
        PROMPTING.store(true, Ordering::SeqCst);
        // Remove a spinner that is on the current line.
        print!("\r\x1b[K");
        let _ = std::io::stdout().flush();
        Self(())
    }
}

impl Default for PromptGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        PROMPTING.store(false, Ordering::SeqCst);
    }
}

/// One line saying what a tool call does, e.g. `Edit src/main.rs`.
pub fn describe_call(name: &str, args: &serde_json::Value) -> String {
    let arg = |key: &str| args[key].as_str().unwrap_or("").trim();
    let text = match name {
        "bash" => format!("$ {}", arg("cmd").lines().next().unwrap_or("")),
        "read_file" => match (args["start_line"].as_u64(), args["end_line"].as_u64()) {
            (Some(a), Some(b)) => format!("Read {}:{a}-{b}", arg("path")),
            (Some(a), None) => format!("Read {}:{a}-", arg("path")),
            _ => format!("Read {}", arg("path")),
        },
        "read_image" => format!("View {}", arg("path")),
        "list_dir" => format!("List {}", args["path"].as_str().unwrap_or(".")),
        "write_file" => format!("Write {}", arg("path")),
        "str_replace" => format!("Edit {}", arg("path")),
        "grep" => match arg("path") {
            "" | "." => format!("Search \"{}\"", arg("pattern")),
            path => format!("Search \"{}\" in {path}", arg("pattern")),
        },
        "glob" => format!("Find {}", arg("pattern")),
        "web_search" => format!("Search the web: {}", arg("query")),
        "web_fetch" => format!("Fetch {}", arg("url")),
        "swarm" => format!(
            "Swarm of {} agents",
            args["tasks"].as_array().map_or(0, Vec::len)
        ),
        "share_note" => "Share a note".to_string(),
        _ => match crate::tools::policy::subject_of(name, args) {
            subject if subject.is_empty() => name.to_string(),
            subject => format!("{name} {subject}"),
        },
    };
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    crate::tools::output::preview(&text, 100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn calls_are_described_on_one_line() {
        let d = |n: &str, a| describe_call(n, &a);
        assert_eq!(d("bash", json!({"cmd": "ls -l\nrm x"})), "$ ls -l");
        assert_eq!(
            d("read_file", json!({"path": "a.rs", "start_line": 3})),
            "Read a.rs:3-"
        );
        assert_eq!(d("grep", json!({"pattern": "x"})), "Search \"x\"");
        assert_eq!(d("other", json!({})), "other");
        assert!(!d("bash", json!({"cmd": "echo \u{1b}[31m"})).contains('\u{1b}'));
    }

    #[tokio::test]
    async fn tools_reach_the_scope_they_run_in() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let scope = TurnScope::new(Some(tx), Some("api".into()));
        scope
            .clone()
            .run(async {
                let current = TurnScope::current();
                assert_eq!(current.agent(), Some("api"));
                current.line("hello");
                current.delegate(|d| d.changed.push("a.rs".into()));
            })
            .await;
        assert_eq!(rx.recv().await, Some(Progress::Note("hello".into())));
        assert_eq!(scope.delegated().changed, ["a.rs"]);
        assert_eq!(TurnScope::current().agent(), None);
    }
}
