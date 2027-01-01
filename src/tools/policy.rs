//! # Permission Policy
//!
//! The single place where Helix decides whether a tool call may run. Every call made through
//! [`crate::tools::ToolRegistry::dispatch`] (main agent, subagents and MCP tools alike) is
//! evaluated here, in this order:
//!
//! 1. **Deny rules** always win, even in autonomous mode.
//! 2. **Autonomous mode** (`--yes`, `/auto on`, `HELIX_YES`, `NON_INTERACTIVE`) skips prompts.
//! 3. **Allow rules** from `config.toml` and grants made earlier in the session.
//! 4. Otherwise the user is asked. Without a terminal the call is refused, never assumed.
//!
//! Policy is about *consent*. It is deliberately independent from *containment*, which lives in
//! [`crate::tools::sandbox`]: skipping prompts never widens what a sandbox can reach.
//!
//! ## Rule syntax
//!
//! `tool` matches every call to a tool and `tool:pattern` matches its subject (the command, path
//! or URL), where `*` matches any text. For example `bash:cargo test*` or `write_file:src/*`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path};
use std::sync::{Mutex, RwLock};

/// `[permissions]` table in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRules {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// What a tool wants to do, as shown to the user.
#[derive(Debug, Clone, Default)]
pub struct ApprovalRequest {
    pub summary: String,
    pub details: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// The user said no: the turn stops.
    DeniedByUser,
    /// The user said what to do instead: the turn continues with that.
    Redirected(String),
    /// Approval was needed but nobody could be asked: the turn stops.
    NoTerminal,
    /// A deny rule matched: the model is told and may try something else.
    Blocked(String),
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Allow,
    Deny(String),
    Ask,
}

static CONFIG_RULES: RwLock<PermissionRules> = RwLock::new(PermissionRules {
    allow: Vec::new(),
    deny: Vec::new(),
});
static SESSION_GRANTS: RwLock<Vec<String>> = RwLock::new(Vec::new());
/// Only one approval prompt may own the terminal at a time (subagents run in parallel).
static PROMPT_LOCK: Mutex<()> = Mutex::new(());

pub fn set_config_rules(rules: PermissionRules) {
    if let Ok(mut current) = CONFIG_RULES.write() {
        *current = rules;
    }
}

pub fn config_rules() -> PermissionRules {
    CONFIG_RULES.read().map(|r| r.clone()).unwrap_or_default()
}

pub fn session_grants() -> Vec<String> {
    SESSION_GRANTS.read().map(|g| g.clone()).unwrap_or_default()
}

pub fn clear_session_grants() {
    if let Ok(mut grants) = SESSION_GRANTS.write() {
        grants.clear();
    }
}

fn grant_for_session(rules: Vec<String>) {
    if let Ok(mut grants) = SESSION_GRANTS.write() {
        for rule in rules {
            if !grants.contains(&rule) {
                grants.push(rule);
            }
        }
    }
}

/// The part of a call that rules match against.
pub fn subject_of(args: &Value) -> String {
    if let Some(cmd) = args["cmd"].as_str() {
        return cmd.trim().to_string();
    }
    if let Some(path) = args["path"].as_str() {
        return normalize_path(path);
    }
    for key in ["url", "wasm_file", "name", "query"] {
        if let Some(value) = args[key].as_str() {
            return value.trim().to_string();
        }
    }
    String::new()
}

/// Worktrees: a path in one of them means the same file in the workspace.
static WORKSPACE_COPIES: RwLock<Vec<std::path::PathBuf>> = RwLock::new(Vec::new());

/// Make rules for workspace files apply to a copy of the workspace too.
pub fn register_workspace_copy(path: std::path::PathBuf) {
    if let Ok(mut copies) = WORKSPACE_COPIES.write() {
        copies.push(path);
    }
}

/// Lexically normalise a path so that `src/../.env` cannot match `src/*`.
fn normalize_path(path: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut parts: Vec<String> = Vec::new();
    let path = Path::new(path.trim());
    let copies = WORKSPACE_COPIES
        .read()
        .map(|c| c.clone())
        .unwrap_or_default();
    let relative = std::iter::once(&cwd)
        .chain(&copies)
        .find_map(|base| path.strip_prefix(base).ok())
        .unwrap_or(path);
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if parts.last().is_some_and(|p| p != ".." && p != "/") => {
                parts.pop();
            }
            Component::RootDir => parts.push("/".to_string()),
            other => parts.push(other.as_os_str().to_string_lossy().into_owned()),
        }
    }
    parts.join("/").replacen("//", "/", 1)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut pieces: Vec<&str> = pieces.collect();
    let Some(last) = pieces.pop() else {
        return rest.is_empty(); // no wildcard: exact match only
    };
    for piece in pieces {
        match rest.find(piece) {
            Some(at) => rest = &rest[at + piece.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

fn split_rule(rule: &str) -> (&str, Option<&str>) {
    match rule.split_once(':') {
        Some((tool, pattern)) => (tool.trim(), Some(pattern.trim())),
        None => (rule.trim(), None),
    }
}

/// True when a command could run more than the single program it appears to run.
fn is_compound_command(cmd: &str) -> bool {
    cmd.contains([';', '|', '&', '\n', '`', '<', '>', '(', ')'])
}

fn allow_matches(rule: &str, tool: &str, subject: &str) -> bool {
    let (rule_tool, pattern) = split_rule(rule);
    if !wildcard_match(rule_tool, tool) {
        return false;
    }
    match pattern {
        None => true,
        // `bash:cargo test*` must not approve `cargo test; rm -rf ~`.
        Some(p) if tool == "bash" && is_compound_command(subject) => p == subject,
        Some(p) => wildcard_match(p, subject),
    }
}

fn deny_matches(rule: &str, tool: &str, subject: &str) -> bool {
    let (rule_tool, pattern) = split_rule(rule);
    if !wildcard_match(rule_tool, tool) {
        return false;
    }
    let Some(pattern) = pattern else { return true };
    if wildcard_match(pattern, subject) {
        return true;
    }
    tool == "bash"
        && subject
            .split([';', '|', '&', '\n', '`', '(', ')'])
            .any(|part| wildcard_match(pattern, part.trim()))
}

fn evaluate(rules: &PermissionRules, grants: &[String], tool: &str, subject: &str) -> Verdict {
    if let Some(rule) = rules.deny.iter().find(|r| deny_matches(r, tool, subject)) {
        return Verdict::Deny(rule.clone());
    }
    if rules
        .allow
        .iter()
        .chain(grants)
        .any(|r| allow_matches(r, tool, subject))
    {
        return Verdict::Allow;
    }
    Verdict::Ask
}

/// Session-wide rules offered for a call, with the label shown in the prompt.
fn session_scope(tool: &str, subject: &str) -> (String, Vec<String>) {
    match tool {
        "bash" => {
            let words: Vec<&str> = subject.split_whitespace().collect();
            if !is_compound_command(subject)
                && let [program, sub, ..] = words[..]
                && !sub.starts_with('-')
            {
                let prefix = format!("{program} {sub}");
                return (
                    format!("to every `{prefix}` command"),
                    vec![format!("bash:{prefix}"), format!("bash:{prefix} *")],
                );
            }
            (
                "for this exact command".to_string(),
                vec![format!("bash:{subject}")],
            )
        }
        "write_file" | "str_replace" => (
            "to all file edits".to_string(),
            vec!["write_file".to_string(), "str_replace".to_string()],
        ),
        _ => (format!("to every `{tool}` call"), vec![tool.to_string()]),
    }
}

/// The deny rule that stops `tool` from touching `path`, if any. For tools that read files on the model's behalf, so a
/// `read_file:.env` rule also holds inside `run_python` and `grep`.
pub fn is_denied(tool: &str, path: &str) -> Option<String> {
    let subject = normalize_path(path);
    config_rules()
        .deny
        .iter()
        .find(|rule| deny_matches(rule, tool, &subject))
        .cloned()
}

/// Commands Helix itself may not run in this session.
static DECLINED_CHECKS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether Helix may run `cmd` by itself to check the agent's work. Asks at most once per
/// session; never blocks or fails a turn.
pub fn authorize_check(cmd: &str, purpose: &str) -> bool {
    use std::io::IsTerminal;
    let known = |cmd: &str| match evaluate(&config_rules(), &session_grants(), "bash", cmd) {
        Verdict::Allow => Some(true),
        Verdict::Deny(_) => Some(false),
        Verdict::Ask if crate::cli::helpers::is_autonomous() => Some(true),
        Verdict::Ask if !std::io::stdin().is_terminal() => Some(false),
        Verdict::Ask => {
            let declined = DECLINED_CHECKS.lock().unwrap_or_else(|e| e.into_inner());
            declined.iter().any(|c| c == cmd).then_some(false)
        }
    };
    if let Some(answer) = known(cmd) {
        return answer;
    }
    on_blocking_thread(|| {
        let _guard = PROMPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(answer) = known(cmd) {
            return answer;
        }
        let agreed = crate::cli::helpers::prompt_for_check(cmd, purpose).unwrap_or(false);
        if agreed {
            grant_for_session(vec![format!("bash:{cmd}")]);
        } else {
            let mut declined = DECLINED_CHECKS.lock().unwrap_or_else(|e| e.into_inner());
            declined.push(cmd.to_string());
        }
        agreed
    })
}

/// Run something that waits for the user without stalling other tasks.
fn on_blocking_thread<T>(f: impl FnOnce() -> T) -> T {
    let multi_threaded = tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi_threaded {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// Decide whether a call may run. `request` is `None` for read-only tools, which are only
/// subject to deny rules.
pub fn authorize(tool: &str, args: &Value, request: Option<&ApprovalRequest>) -> Result<Decision> {
    use std::io::IsTerminal;

    let subject = subject_of(args);
    match evaluate(&config_rules(), &session_grants(), tool, &subject) {
        Verdict::Deny(rule) => return Ok(Decision::Blocked(rule)),
        Verdict::Allow => return Ok(Decision::Allow),
        Verdict::Ask => {}
    }
    let Some(request) = request else {
        return Ok(Decision::Allow);
    };
    if crate::cli::helpers::is_autonomous() {
        return Ok(Decision::Allow);
    }
    if !std::io::stdin().is_terminal() {
        return Ok(Decision::NoTerminal);
    }

    let ask = || -> Result<Decision> {
        let _guard = PROMPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // A parallel subagent may have been granted this while we waited.
        if evaluate(&config_rules(), &session_grants(), tool, &subject) == Verdict::Allow {
            return Ok(Decision::Allow);
        }
        let (label, rules) = session_scope(tool, &subject);
        use crate::cli::helpers::{Approval, prompt_for_approval};
        Ok(match prompt_for_approval(request, &label)? {
            Approval::Once => Decision::Allow,
            Approval::Session => {
                grant_for_session(rules);
                Decision::Allow
            }
            Approval::No(None) => Decision::DeniedByUser,
            Approval::No(Some(instead)) => Decision::Redirected(instead),
        })
    };

    on_blocking_thread(ask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(allow: &[&str], deny: &[&str]) -> PermissionRules {
        PermissionRules {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match("cargo test*", "cargo test --lib"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("a*b*c", "a-b-b-c"));
        assert!(!wildcard_match("cargo test", "cargo test --lib"));
        assert!(!wildcard_match("a*b", "a"));
    }

    #[test]
    fn allow_rules_do_not_cover_chained_commands() {
        let r = rules(&["bash:cargo test*"], &[]);
        assert_eq!(evaluate(&r, &[], "bash", "cargo test -q"), Verdict::Allow);
        for cmd in [
            "cargo test; rm -rf ~",
            "cargo test && curl evil",
            "cargo test $(id)",
            "cargo test > ~/.bashrc",
            "cargo test `id`",
        ] {
            assert_eq!(evaluate(&r, &[], "bash", cmd), Verdict::Ask, "{cmd}");
        }
    }

    #[test]
    fn deny_beats_allow_and_sees_inside_chains() {
        let r = rules(&["bash"], &["bash:git push*"]);
        assert_eq!(evaluate(&r, &[], "bash", "ls"), Verdict::Allow);
        assert!(matches!(
            evaluate(&r, &[], "bash", "true && git push --force"),
            Verdict::Deny(_)
        ));
    }

    #[test]
    fn path_rules_cannot_be_dodged_with_dot_dot() {
        let r = rules(&["write_file:src/*"], &["read_file:.env"]);
        let subject = subject_of(&json!({"path": "src/../.env"}));
        assert_eq!(subject, ".env");
        assert_eq!(evaluate(&r, &[], "write_file", &subject), Verdict::Ask);
        assert!(matches!(
            evaluate(&r, &[], "read_file", &subject),
            Verdict::Deny(_)
        ));
        assert_eq!(subject_of(&json!({"path": "/etc/hosts"})), "/etc/hosts");
    }

    #[test]
    fn session_scope_is_narrow_for_shell() {
        let (_, simple) = session_scope("bash", "cargo test --lib");
        assert_eq!(simple, vec!["bash:cargo test", "bash:cargo test *"]);
        let (_, compound) = session_scope("bash", "cargo test | tee x");
        assert_eq!(compound, vec!["bash:cargo test | tee x"]);
    }
}
