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
//! Paths may be relative to the workspace, absolute or start with `~/`.

use super::sandbox::SandboxMode;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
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

/// The argument of `tool` that rules match against. Tools ignore arguments they do not know, so a
/// call must not be judged by one of those.
fn subject_keys(tool: &str) -> &'static [&'static str] {
    match tool {
        "bash" => &["cmd"],
        "web_fetch" => &["url"],
        "web_search" => &["query"],
        "wasm_execute" => &["wasm_file"],
        "add_skill" => &["name"],
        _ if takes_path(tool) => &["path"],
        _ => &["cmd", "path", "url", "wasm_file", "name", "query"],
    }
}

fn takes_path(tool: &str) -> bool {
    matches!(
        tool,
        "read_file" | "read_image" | "write_file" | "str_replace" | "list_dir" | "grep" | "glob"
    )
}

/// The part of a call that rules match against.
pub fn subject_of(tool: &str, args: &Value) -> String {
    for key in subject_keys(tool) {
        if let Some(value) = args[*key].as_str() {
            return match *key {
                "path" => normalize_path(value),
                _ => value.trim().to_string(),
            };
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

static SANDBOX_MODE: RwLock<SandboxMode> = RwLock::new(SandboxMode::Local);

/// Containers have their own paths for the files of the workspace.
pub fn set_sandbox_mode(mode: SandboxMode) {
    if let Ok(mut current) = SANDBOX_MODE.write() {
        *current = mode;
    }
}

/// Make a path absolute and resolve `.` and `..` in it.
fn absolute(path: &str) -> PathBuf {
    let mode = SANDBOX_MODE.read().map(|m| *m).unwrap_or_default();
    absolute_in(mode, path)
}

fn absolute_in(mode: SandboxMode, path: &str) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    let path = super::sandbox::host_path(mode, &cwd, path.trim());
    let mut full = PathBuf::new();
    for component in cwd.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                full.pop();
            }
            other => full.push(other),
        }
    }
    full
}

fn with_slashes(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// The same text for every way to write a path: relative to the workspace for files in it,
/// absolute for all others. So `src/../.env` cannot match `src/*`.
fn normalize_path(path: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let full = absolute(path);
    let copies = WORKSPACE_COPIES
        .read()
        .map(|c| c.clone())
        .unwrap_or_default();
    let relative = std::iter::once(&cwd)
        .chain(&copies)
        .find_map(|base| full.strip_prefix(base).ok())
        .unwrap_or(&full);
    with_slashes(relative)
}

/// Whether the pattern of a rule covers `subject`. Patterns for paths may be written relative to
/// the workspace, absolute or with `~`.
fn pattern_matches(pattern: &str, tool: &str, subject: &str) -> bool {
    if wildcard_match(pattern, subject) {
        return true;
    }
    if !takes_path(tool) {
        return false;
    }
    let home = directories::BaseDirs::new();
    let pattern = match (pattern.strip_prefix("~/"), &home) {
        (Some(rest), Some(dirs)) => with_slashes(&dirs.home_dir().join(rest)),
        _ => pattern.to_string(),
    };
    wildcard_match(&normalize_path(&pattern), subject)
        || Path::new(&pattern).is_absolute()
            && wildcard_match(
                &with_slashes(&absolute(&pattern)),
                &with_slashes(&absolute(subject)),
            )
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
        Some(p) => pattern_matches(p, tool, subject),
    }
}

/// Marks a grant for one exact command, in which `*` is no wildcard.
const EXACT: &str = "bash=";

fn grant_matches(grant: &str, tool: &str, subject: &str) -> bool {
    match grant.strip_prefix(EXACT) {
        Some(command) => tool == "bash" && command == subject,
        None => allow_matches(grant, tool, subject),
    }
}

fn deny_matches(rule: &str, tool: &str, subject: &str) -> bool {
    let (rule_tool, pattern) = split_rule(rule);
    if !wildcard_match(rule_tool, tool) {
        return false;
    }
    let Some(pattern) = pattern else { return true };
    if pattern_matches(pattern, tool, subject) {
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
    if rules.allow.iter().any(|r| allow_matches(r, tool, subject))
        || grants.iter().any(|g| grant_matches(g, tool, subject))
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
                && !program.contains('*')
                && !sub.contains('*')
            {
                let prefix = format!("{program} {sub}");
                return (
                    format!("to every `{prefix}` command"),
                    vec![format!("bash:{prefix}"), format!("bash:{prefix} *")],
                );
            }
            (
                "for this exact command".to_string(),
                vec![format!("{EXACT}{subject}")],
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
            grant_for_session(vec![format!("{EXACT}{cmd}")]);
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

    let subject = subject_of(tool, args);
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
        let subject = subject_of("read_file", &json!({"path": "src/../.env"}));
        assert_eq!(subject, ".env");
        assert_eq!(evaluate(&r, &[], "write_file", &subject), Verdict::Ask);
        assert!(matches!(
            evaluate(&r, &[], "read_file", &subject),
            Verdict::Deny(_)
        ));
        #[cfg(unix)]
        assert_eq!(
            subject_of("read_file", &json!({"path": "/etc/hosts"})),
            "/etc/hosts"
        );
    }

    #[test]
    fn every_way_to_write_a_path_is_the_same_file() {
        let here = std::env::current_dir().unwrap();
        let folder = here.file_name().unwrap().to_string_lossy();
        let full = here.join(".env").to_string_lossy().into_owned();
        let paths = [
            ".env".to_string(),
            "./.env".to_string(),
            format!("../{folder}/.env"),
            here.join("x/../.env").to_string_lossy().into_owned(),
            full,
        ];
        let folder_rule = format!("{}/*", here.display());
        for path in &paths {
            let subject = subject_of("read_file", &json!({"path": path}));
            assert_eq!(subject, ".env", "{path}");
            for pattern in paths.iter().chain([&folder_rule]) {
                let rule = format!("read_file:{pattern}");
                assert!(deny_matches(&rule, "read_file", &subject), "{rule}");
            }
        }
        let other = subject_of("read_file", &json!({"path": "src/main.rs"}));
        assert!(!deny_matches("read_file:./.env", "read_file", &other));
    }

    #[test]
    fn paths_in_a_container_are_the_files_of_the_workspace() {
        let here = std::env::current_dir().unwrap();
        for path in [
            ".env",
            "./.env",
            "/workspace/.env",
            "/workspace//x/../.env",
            "/.env",
            &here.join(".env").to_string_lossy(),
        ] {
            let found = absolute_in(SandboxMode::Docker, path);
            assert_eq!(found, here.join(".env"), "{path}");
        }
        let found = absolute_in(SandboxMode::Wasm, "//.env");
        assert_eq!(found, here.join(".env"));
    }

    #[test]
    fn unknown_arguments_do_not_change_what_a_call_is() {
        let args = json!({"path": ".env", "cmd": "x", "url": "y"});
        assert_eq!(subject_of("read_file", &args), ".env");
        let args = json!({"url": "http://a", "path": "b", "cmd": "c"});
        assert_eq!(subject_of("web_fetch", &args), "http://a");
        assert_eq!(
            subject_of("bash", &json!({"cmd": " ls ", "path": "b"})),
            "ls"
        );
    }

    #[test]
    fn a_star_in_an_approved_command_is_no_wildcard() {
        let (label, grants) = session_scope("bash", "rm build/*");
        assert_eq!(label, "for this exact command");
        let none = rules(&[], &[]);
        assert_eq!(
            evaluate(&none, &grants, "bash", "rm build/*"),
            Verdict::Allow
        );
        for cmd in ["rm build/../../other", "rm build/x /etc"] {
            assert_eq!(evaluate(&none, &grants, "bash", cmd), Verdict::Ask, "{cmd}");
        }
        let (_, grants) = session_scope("bash", "rm -rf build/*");
        assert_eq!(
            evaluate(&none, &grants, "bash", "rm -rf build/../../other"),
            Verdict::Ask
        );
    }

    #[test]
    fn session_scope_is_narrow_for_shell() {
        let (_, simple) = session_scope("bash", "cargo test --lib");
        assert_eq!(simple, vec!["bash:cargo test", "bash:cargo test *"]);
        let (_, compound) = session_scope("bash", "cargo test | tee x");
        assert_eq!(compound, vec!["bash=cargo test | tee x"]);
    }
}
