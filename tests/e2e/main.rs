//! End-to-end tests: the real `helix` binary against a scripted model server.
//!
//! Each test runs `helix run` in its own workspace and home directory, so nothing here needs
//! network access, a real model or the user's configuration. The interactive terminal is tested in
//! `terminal.rs`.
//!
//! `HELIX_TEST_BIN` tests another program than the one cargo built, such as a release download.

#[cfg(unix)]
mod terminal;

use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

enum Reply {
    Calls(Vec<(&'static str, Value)>),
    Text(&'static str),
    CutOff(&'static str),
    BadRequest(&'static str),
    Unprocessable(&'static str),
    Overloaded,
}
use Reply::{BadRequest, Calls, CutOff, Overloaded, Text, Unprocessable};

type Script = VecDeque<Reply>;

fn call(name: &'static str, args: Value) -> Reply {
    Calls(vec![(name, args)])
}

struct Model {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    /// Replies for subagents by id. Without an entry they list the directory once.
    agents: Arc<Mutex<HashMap<&'static str, Script>>>,
}

impl Model {
    /// Serve `script` to requests that offer tools, then "done". Requests without tools
    /// (summaries, reflection) always get "SIDE ANSWER".
    fn start(script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let agents = Arc::<Mutex<HashMap<_, _>>>::default();
        let (log, team) = (requests.clone(), agents.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, script, team) = (log.clone(), script.clone(), team.clone());
                std::thread::spawn(move || serve(stream, &log, &script, &team));
            }
        });
        Self {
            url,
            requests,
            agents,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    /// Conversations sent by the main agent.
    fn main_requests(&self) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|r| r.get("tools").is_some() && !is_subagent(r))
            .collect()
    }

    /// The result the model saw for its last tool call.
    fn last_result(&self) -> String {
        let last = self.main_requests().pop().expect("a request");
        let messages = last["messages"].as_array().unwrap();
        let result = messages.iter().rev().find(|m| m["role"] == "tool");
        result.unwrap()["content"].as_str().unwrap().to_string()
    }
}

fn is_subagent(request: &Value) -> bool {
    request["messages"][0]["content"]
        .as_str()
        .is_some_and(|s| s.contains("subagent"))
}

fn serve(
    mut stream: TcpStream,
    log: &Mutex<Vec<Value>>,
    script: &Mutex<Script>,
    agents: &Mutex<HashMap<&'static str, Script>>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    if !first.starts_with("POST") {
        respond(&mut stream, "200 OK", "application/json", r#"{"data":[]}"#);
        return;
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let request: Value = serde_json::from_slice(&body).unwrap();
    let after_tool = request["messages"].as_array().unwrap().last().unwrap()["role"] == "tool";
    log.lock().unwrap().push(request.clone());

    let reply = if request.get("tools").is_none() {
        Text("SIDE ANSWER")
    } else if is_subagent(&request) {
        let mut agents = agents.lock().unwrap();
        let briefing = request["messages"][1]["content"].as_str().unwrap_or("");
        let script = agents
            .iter_mut()
            .find(|(id, _)| briefing.contains(&format!("You are agent '{id}'")));
        match script {
            Some((_, script)) => script.pop_front().unwrap_or(Text("done")),
            None if after_tool => Text("subagent finished"),
            None => call("list_dir", json!({"path": "."})),
        }
    } else {
        script.lock().unwrap().pop_front().unwrap_or(Text("done"))
    };

    let (message, finish) = match reply {
        BadRequest(text) => {
            let body = json!({"error": {"message": text}}).to_string();
            respond(&mut stream, "400 Bad Request", "application/json", &body);
            return;
        }
        Unprocessable(text) => {
            let body = json!({"detail": [{"msg": text}]}).to_string();
            let status = "422 Unprocessable Entity";
            respond(&mut stream, status, "application/json", &body);
            return;
        }
        Overloaded => {
            let status = "503 Service Unavailable\r\nRetry-After: 0";
            respond(&mut stream, status, "text/plain", "busy");
            return;
        }
        Text(text) => (json!({"role": "assistant", "content": text}), "stop"),
        CutOff(text) => (json!({"role": "assistant", "content": text}), "length"),
        Calls(calls) => {
            let step = log.lock().unwrap().len();
            let calls: Vec<Value> = calls
                .into_iter()
                .enumerate()
                .map(|(i, (name, args))| {
                    json!({"index": i, "id": format!("c{step}_{i}"), "type": "function",
                           "function": {"name": name, "arguments": args.to_string()}})
                })
                .collect();
            let message = json!({"role": "assistant", "content": null, "tool_calls": calls});
            (message, "tool_calls")
        }
    };
    let usage = json!({"prompt_tokens": 100, "completion_tokens": 10});
    if request["stream"] == true {
        let chunk = json!({"choices": [{"delta": message, "finish_reason": finish}]});
        let last = json!({"choices": [], "usage": usage});
        let body = format!("data: {chunk}\n\ndata: {last}\n\ndata: [DONE]\n\n");
        respond(&mut stream, "200 OK", "text/event-stream", &body);
    } else {
        let choice = json!({"message": message, "finish_reason": finish});
        let body = json!({"choices": [choice], "usage": usage}).to_string();
        respond(&mut stream, "200 OK", "application/json", &body);
    }
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// `git` in `dir`, also when the tests were started by a git hook, which would point it elsewhere.
fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    cmd
}

struct Workspace {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Not on Windows, where this gives a `\\\\?\\` path that programs do not accept.
        #[cfg(unix)]
        let base = dir.path().canonicalize().unwrap();
        #[cfg(windows)]
        let base = dir.path().to_path_buf();
        let (root, home) = (base.join("work"), base.join("home"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        Self {
            _dir: dir,
            root,
            home,
        }
    }

    fn git() -> Self {
        let ws = Self::new();
        ws.write("f.txt", "committed\n");
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["add", "-A"],
            &["commit", "-qm", "init"],
        ] {
            let ok = git(&ws.root).args(args).status();
            assert!(ok.unwrap().success());
        }
        ws
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.root.join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join(name)).unwrap()
    }

    fn exists(&self, name: &str) -> bool {
        self.root.join(name).exists()
    }

    /// Write a config file using `model` with extra top-level lines and tables.
    fn configure(&self, model: &Model, sandbox: &str, extra: &str) {
        let config = format!(
            "active_provider = \"Mock\"\nactive_model = \"mock\"\nsandbox_mode = \"{sandbox}\"\n\
             context_window_override = 32000\n\n\
             [[providers]]\nname = \"Mock\"\nbase_url = \"{}\"\napi_format = \"open_ai_compatible\"\n\n{extra}\n",
            model.url
        );
        std::fs::write(self.config_path(), config).unwrap();
    }

    fn config_path(&self) -> PathBuf {
        let dir = self.home.join("config");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    fn helix(&self, args: &[&str]) -> Command {
        let mut cmd = self.program();
        cmd.arg("run")
            .arg("fix it")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Helix in this workspace, without arguments and without the caller's environment.
    fn program(&self) -> Command {
        let program = std::env::var_os("HELIX_TEST_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_helix").into());
        let mut cmd = Command::new(program);
        let kept = PASSED_ON
            .iter()
            .filter_map(|name| Some((name, std::env::var_os(name)?)));
        cmd.current_dir(&self.root)
            .env_clear()
            .envs(kept)
            .envs(toolchain())
            .env(HOME, &self.home)
            .env("CARGO_NET_OFFLINE", "true")
            .env("HELIX_HOME", &self.home)
            .env("HELIX_NO_MEMORY", "1")
            .env("HELIX_WORKTREE_DIR", self.home.join("worktrees"));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.helix(args).output().unwrap()
    }
}

const HOME: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

/// Variables that programs need to run at all, and the one for `cargo llvm-cov`.
const PASSED_ON: &[&str] = &[
    "PATH",
    "LLVM_PROFILE_FILE",
    "APPDATA",
    "COMSPEC",
    "LOCALAPPDATA",
    "PATHEXT",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "SystemDrive",
    "SystemRoot",
    "TEMP",
    "TMP",
    "windir",
];

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// The same command for `sh` and for `cmd.exe`.
fn shell<'a>(unix: &'a str, windows: &'a str) -> &'a str {
    if cfg!(windows) { windows } else { unix }
}

fn sleep_1() -> &'static str {
    shell("sleep 1", "ping -n 2 127.0.0.1 >nul")
}

/// Where rustup and cargo keep their files, which tests must find although they change `HOME`.
fn toolchain() -> Vec<(&'static str, PathBuf)> {
    let home = PathBuf::from(std::env::var_os(HOME).unwrap());
    [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")]
        .into_iter()
        .map(|(name, dir)| {
            let set = std::env::var_os(name).map(PathBuf::from);
            (name, set.unwrap_or_else(|| home.join(dir)))
        })
        .collect()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn local(script: Vec<Reply>, extra: &str) -> (Workspace, Model) {
    let (ws, model) = (Workspace::git(), Model::start(script));
    ws.configure(&model, "local", extra);
    (ws, model)
}

// ── Consent ─────────────────────────────────────

#[test]
fn nothing_changes_without_approval() {
    let write = || call("write_file", json!({"path": "new.txt", "content": "x"}));
    let (ws, model) = local(vec![write()], "");
    let out = ws.run(&[]);
    assert!(!out.status.success());
    assert!(!ws.exists("new.txt"));
    assert!(text(&out).contains("--yes"), "{}", text(&out));
    assert_eq!(model.requests().len(), 1, "the turn must stop");

    let (ws, _model) = local(vec![write()], "");
    assert!(ws.run(&["--yes"]).status.success());
    assert_eq!(ws.read("new.txt"), "x");
}

#[test]
fn permission_rules_apply_without_a_terminal() {
    let script = || {
        vec![
            call("read_file", json!({"path": "./.env"})),
            call("read_file", json!({"path": "../work/.env"})),
            call("read_file", json!({"path": ".env", "cmd": "x"})),
            call("grep", json!({"pattern": "hunter"})),
            call("bash", json!({"cmd": "echo allowed > ok.txt"})),
            call("bash", json!({"cmd": "true && git push"})),
        ]
    };
    let rules = "[permissions]\nallow = [\"bash:echo allowed > ok.txt\"]\ndeny = [\"read_file:.env\", \"bash:git push*\"]";
    let (ws, model) = local(script(), rules);
    ws.write(".env", "PASS=hunter2\n");
    let out = ws.run(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(ws.exists("ok.txt"));
    assert!(model.last_result().contains("deny rule"));
    let everything = Value::from(model.requests()).to_string();
    assert!(!everything.contains("hunter2"));

    // Deny rules hold in autonomous mode too.
    let (ws, model) = local(script(), rules);
    assert!(ws.run(&["--yes"]).status.success());
    assert!(model.last_result().contains("deny rule"));
}

#[test]
fn a_denied_call_leaves_a_valid_conversation() {
    let (ws, _model) = local(
        vec![Calls(vec![
            ("write_file", json!({"path": "a", "content": "x"})),
            ("write_file", json!({"path": "b", "content": "x"})),
        ])],
        "",
    );
    let trajectory = ws.home.join("t.json");
    let out = ws.run(&["--output-trajectory", trajectory.to_str().unwrap()]);
    assert!(!out.status.success());
    let t: Value = serde_json::from_slice(&std::fs::read(trajectory).unwrap()).unwrap();
    let history = t["history"].as_array().unwrap();
    let results = history.iter().filter(|m| m["role"] == "tool").count();
    assert_eq!(results, 2);
}

#[test]
fn project_mcp_servers_need_trust() {
    let config = |ws: &Workspace| {
        let server = if cfg!(windows) {
            json!({"command": "cmd", "args": ["/c", "type nul > ran"]})
        } else {
            json!({"command": "touch", "args": [ws.root.join("ran")]})
        };
        json!({"mcpServers": {"x": server}}).to_string()
    };
    let (ws, _model) = local(vec![], "");
    ws.write("mcp_config.json", &config(&ws));
    let out = ws.run(&["--yes"]);
    assert!(!ws.exists("ran"), "--yes must not start project servers");
    assert!(text(&out).contains("--trust-project-mcp"), "{}", text(&out));

    ws.run(&["--yes", "--trust-project-mcp"]);
    assert!(ws.exists("ran"));
}

#[test]
fn a_broken_config_is_an_error() {
    let (ws, model) = local(vec![], "[permissions]\ndeny = \"oops\"");
    let out = ws.run(&["--yes"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("Invalid configuration"));
    assert!(model.requests().is_empty());
}

// ── Containment ─────────────────────────────────

#[test]
fn yes_does_not_widen_the_sandbox() {
    for mode in ["local", "wasm", "worktree"] {
        let ws = Workspace::git();
        let args = json!({"path": "../escaped.txt", "content": "x"});
        let model = Model::start(vec![call("write_file", args)]);
        ws.configure(&model, mode, "");
        ws.run(&["--yes"]);
        assert!(!ws.root.join("../escaped.txt").exists(), "{mode}");
        assert!(model.last_result().starts_with("Error"), "{mode}");
    }
}

/// Commands may write to the repository, but not elsewhere unless the user says so.
#[test]
#[cfg(target_os = "linux")]
fn commands_write_only_to_the_workspace() {
    let modules = std::fs::read_to_string("/sys/kernel/security/lsm").unwrap_or_default();
    if !modules.contains("landlock") {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    // Temporary directories are writable, so this one must be somewhere else.
    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let file = outside.path().join("f");
    let script = || {
        let cmd = format!(
            "mkdir -p a b && echo x > a/f && mv a/f b/f && git add b && git commit -qm t && echo DONE; echo y > {}",
            file.display()
        );
        vec![call("bash", json!({ "cmd": cmd }))]
    };
    let (ws, model) = local(script(), "");
    assert!(ws.run(&["--yes"]).status.success());
    let seen = model.requests()[1].to_string();
    assert!(
        seen.contains("DONE") && seen.contains("[confine]"),
        "{seen}"
    );
    assert!(ws.exists("b/f") && !file.exists());

    let (ws, _model) = local(script(), "");
    ws.run(&["--yes", "--allow-outside-workspace"]);
    assert!(file.exists());
    std::fs::remove_file(&file).unwrap();

    let writable = format!("[confine]\nwritable = [{:?}]", outside.path());
    let (ws, _model) = local(script(), &writable);
    ws.run(&["--yes"]);
    assert!(file.exists());
}

#[test]
fn leaving_the_workspace_is_a_separate_choice() {
    let args = json!({"path": "../out.txt", "content": "x"});
    let (ws, _model) = local(vec![call("write_file", args)], "");
    ws.run(&["--yes", "--allow-outside-workspace"]);
    assert!(ws.root.join("../out.txt").exists());
}

// ── Worktrees ───────────────────────────────────

fn worktree(script: Vec<Reply>) -> (Workspace, Model) {
    let (ws, model) = (Workspace::git(), Model::start(script));
    ws.configure(&model, "worktree", "");
    (ws, model)
}

#[test]
fn worktree_merges_new_directories_and_keeps_uncommitted_work() {
    let (ws, _model) = worktree(vec![
        call(
            "write_file",
            json!({"path": "newdir/a.txt", "content": "agent"}),
        ),
        call("bash", json!({"cmd": "echo agent>> f.txt"})),
    ]);
    ws.write("f.txt", "committed\nmine, uncommitted\n");
    let out = ws.run(&["--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(ws.read("newdir/a.txt"), "agent");
    let end = shell("\n", "\r\n");
    assert_eq!(
        ws.read("f.txt"),
        format!("committed\nmine, uncommitted\nagent{end}")
    );
}

#[test]
fn worktree_never_overwrites_concurrent_edits() {
    let ws = Workspace::git();
    let target = ws.root.join("f.txt");
    // The "user" edits the original file while the agent is working on its copy.
    let and = shell(";", "&");
    let cmd = format!("echo agent> f.txt{and} echo user> {}", target.display());
    let model = Model::start(vec![call("bash", json!({"cmd": cmd}))]);
    ws.configure(&model, "worktree", "");
    let out = ws.run(&["--yes"]);
    assert_eq!(ws.read("f.txt").trim_end(), "user");
    assert!(text(&out).contains("f.txt"), "{}", text(&out));
}

/// Git sets `GIT_DIR` for hooks. Helix must still work on the repository it was started in.
#[test]
fn a_surrounding_git_hook_does_not_redirect_helix() {
    for mode in ["local", "worktree"] {
        let (ws, other) = (Workspace::git(), Workspace::git());
        let commit = "git add -A && git commit -qm agent";
        let model = Model::start(vec![
            write("new.txt", "x"),
            call("bash", json!({ "cmd": commit })),
        ]);
        ws.configure(&model, mode, "");
        let out = ws
            .helix(&["--yes"])
            .env("GIT_DIR", other.root.join(".git"))
            .env("GIT_INDEX_FILE", other.root.join(".git/index"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(ws.read("new.txt"), "x", "{mode}");
        let log = git(&other.root)
            .args(["log", "--all", "--format=%s"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&log.stdout).trim(),
            "init",
            "{mode}"
        );
        let status = git(&other.root)
            .args(["status", "--short"])
            .output()
            .unwrap();
        assert!(status.stdout.is_empty(), "{mode}: {status:?}");
    }
}

// ── Robustness ──────────────────────────────────

#[test]
fn odd_file_contents_do_not_confuse_the_agent() {
    let content = format!("{}é{}", "a".repeat(199), "b".repeat(50));
    let (ws, model) = local(
        vec![
            call("write_file", json!({"path": "u.txt", "content": content})),
            call("read_file", json!({"path": "log.txt"})),
        ],
        "",
    );
    ws.write("log.txt", "User denied access. Error: failed\n");
    let out = ws.run(&["--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(model.last_result().contains("User denied access"));
    let side = model.requests().len() - model.main_requests().len();
    assert_eq!(side, 0, "no reflection for a successful read");
}

#[test]
fn a_real_tool_error_triggers_one_reflection() {
    let (ws, model) = local(vec![call("read_file", json!({"path": "missing"}))], "");
    assert!(ws.run(&["--yes"]).status.success());
    let side = model.requests().len() - model.main_requests().len();
    assert_eq!(side, 1);
    let last = model.main_requests().pop().unwrap();
    assert!(last["messages"].to_string().contains("SIDE ANSWER"));

    // The model has to compare where it is with where the request wants it to be.
    let requests = model.requests();
    let asked = requests.iter().find(|r| r.get("tools").is_none()).unwrap();
    let asked = asked["messages"].to_string();
    for part in [
        "Current state:",
        "Target state:",
        "Gap:",
        "fix it",
        "missing",
    ] {
        assert!(asked.contains(part), "{part} is missing in {asked}");
    }

    let (ws, model) = local(vec![call("read_file", json!({"path": "missing"}))], "");
    ws.run(&["--yes", "--no-reflection"]);
    assert_eq!(model.requests().len(), 2);
}

#[cfg(unix)]
fn wait_for(path: &Path, child: &mut Child) {
    let start = Instant::now();
    while !path.exists() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out");
        assert!(child.try_wait().unwrap().is_none(), "helix exited early");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[cfg(unix)]
fn cancelling_stops_running_commands() {
    let cmd = "touch started; sleep 6; touch orphan.txt";
    // Several at once: exiting before the command was killed would only show now and then.
    let cancelled: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(move || {
                let (ws, model) = local(vec![call("bash", json!({"cmd": cmd}))], "");
                let trajectory = ws.home.join("t.json");
                let mut child = ws
                    .helix(&["--yes", "--output-trajectory", trajectory.to_str().unwrap()])
                    .spawn()
                    .unwrap();
                wait_for(&ws.root.join("started"), &mut child);
                let started = Instant::now();
                let pid = child.id().to_string();
                Command::new("kill").args(["-INT", &pid]).status().unwrap();
                assert!(!child.wait().unwrap().success());
                let stopped = started.elapsed();
                assert!(stopped < Duration::from_secs(5), "took {stopped:?} to stop");
                let t: Value = serde_json::from_slice(&std::fs::read(trajectory).unwrap()).unwrap();
                assert_eq!(t["usage"]["input"], 100);
                (ws, model)
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|run| run.join().unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(6_500));
    let left = cancelled.iter().filter(|(ws, _)| ws.exists("orphan.txt"));
    assert_eq!(left.count(), 0, "commands kept running");
}

#[test]
fn command_timeouts_return_partial_output() {
    let cmd = shell(
        "echo partial; sleep 30",
        "echo partial& ping -n 30 127.0.0.1 >nul",
    );
    let args = json!({"cmd": cmd, "timeout_secs": 1});
    let (ws, model) = local(vec![call("bash", args)], "");
    assert!(ws.run(&["--yes"]).status.success());
    let result = model.last_result();
    assert!(result.contains("partial") && result.contains("killed after 1s"));
}

#[test]
#[cfg(unix)]
#[ignore = "needs Docker and the rust:latest image"]
fn docker_containers_end_with_helix() {
    for kill in [false, true] {
        let seconds = if kill { 30 } else { 1 };
        let cmd = format!("touch started; sleep {seconds}");
        let model = Model::start(vec![call("bash", json!({"cmd": cmd}))]);
        let ws = Workspace::git();
        ws.configure(&model, "docker", "");
        let mut child = ws.helix(&["--yes"]).spawn().unwrap();
        let filter = format!("name=-{}$", child.id());
        let containers = || {
            let ps = Command::new("docker")
                .args(["ps", "-aq", "--filter", &filter])
                .output();
            String::from_utf8(ps.unwrap().stdout).unwrap()
        };
        wait_for(&ws.root.join("started"), &mut child);
        assert!(!containers().is_empty());
        if kill {
            child.kill().unwrap();
        }
        assert_eq!(child.wait().unwrap().success(), !kill);
        let start = Instant::now();
        while !containers().is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "container left behind"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// ── Swarm ───────────────────────────────────────

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n";

fn write(path: &str, content: &str) -> Reply {
    call("write_file", json!({"path": path, "content": content}))
}

/// Start a run whose lead agent begins a swarm of `tasks`.
fn swarm(tasks: Value, agents: Vec<(&'static str, Vec<Reply>)>) -> (Workspace, Model) {
    let lead = call("swarm", json!({"goal": "the goal", "tasks": tasks}));
    let (ws, model) = local(vec![lead], "");
    ws.write("shared.txt", LINES);
    *model.agents.lock().unwrap() = agents
        .into_iter()
        .map(|(id, script)| (id, script.into()))
        .collect();
    (ws, model)
}

#[test]
fn swarm_agents_work_in_parallel_and_their_changes_are_merged() {
    let (ws, model) = swarm(
        json!([
            {"id": "top", "task": "edit the top"},
            {"id": "bottom", "task": "edit the bottom"},
            {"id": "last", "task": "build on top", "depends_on": ["top"]}
        ]),
        vec![
            (
                "top",
                vec![
                    call("bash", json!({"cmd": sleep_1()})),
                    write("shared.txt", &LINES.replace('1', "one")),
                    Text("TOP RESULT"),
                ],
            ),
            (
                "bottom",
                vec![
                    call("bash", json!({"cmd": sleep_1()})),
                    write("shared.txt", &LINES.replace('7', "seven")),
                    Text("BOTTOM RESULT"),
                ],
            ),
            (
                "last",
                vec![
                    call(
                        "bash",
                        json!({"cmd": shell("cp shared.txt last.txt", "copy shared.txt last.txt")}),
                    ),
                    Text("LAST RESULT"),
                ],
            ),
        ],
    );
    let trajectory = ws.home.join("t.json");
    let output = ws.run(&["--yes", "--output-trajectory", trajectory.to_str().unwrap()]);
    assert!(output.status.success(), "{}", text(&output));

    // Edits to the same file are combined, and a dependent agent starts from the merged state.
    assert_eq!(ws.read("shared.txt"), "one\n2\n3\n4\n5\n6\nseven\n");
    assert!(ws.read("last.txt").starts_with("one\n"));
    let leftover = std::fs::read_dir(ws.home.join("worktrees/work")).unwrap();
    assert_eq!(leftover.count(), 0);

    let report = model.last_result();
    for part in ["3 of 3", "TOP RESULT", "BOTTOM RESULT", "LAST RESULT"] {
        assert!(report.contains(part), "{report}");
    }
    let requests = model.requests();
    let briefing = |id: &str| {
        requests
            .iter()
            .filter(|r| is_subagent(r))
            .filter_map(|r| r["messages"][1]["content"].as_str())
            .find(|text| text.contains(&format!("You are agent '{id}'")))
            .unwrap()
            .to_string()
    };
    assert!(briefing("last").contains("TOP RESULT"));
    assert!(!briefing("last").contains("BOTTOM RESULT"));
    assert!(briefing("top").contains("the goal") && briefing("top").contains("edit the bottom"));

    // The tokens of all agents are counted.
    let t: Value = serde_json::from_slice(&std::fs::read(trajectory).unwrap()).unwrap();
    assert_eq!(t["usage"]["input"], 100 * requests.len());
}

#[test]
fn swarm_conflicts_and_failures_are_reported_and_nothing_is_lost() {
    let (ws, model) = swarm(
        json!([
            {"id": "a", "task": "x"},
            {"id": "b", "task": "y"},
            {"id": "broken", "task": "z"},
            {"id": "never", "task": "w", "depends_on": ["broken"]}
        ]),
        vec![
            (
                "a",
                vec![
                    call("bash", json!({"cmd": sleep_1()})),
                    write("f.txt", "A\n"),
                ],
            ),
            (
                "b",
                vec![
                    call("bash", json!({"cmd": sleep_1()})),
                    write("f.txt", "B\n"),
                ],
            ),
            (
                "broken",
                vec![write("partial.txt", "x"), Text(""), Text("")],
            ),
        ],
    );
    ws.run(&["--yes"]);
    let report = model.last_result();
    assert!(
        report.contains("2 of 4") && report.contains("NOT MERGED"),
        "{report}"
    );
    assert!(report.contains("because 'broken' failed"), "{report}");
    assert!(!ws.exists("partial.txt"));
    let merged = ws.read("f.txt");
    let other = if merged == "A\n" { "B\n" } else { "A\n" };
    let branch = report.split("git show ").nth(1).unwrap();
    let branch = branch.split(':').next().unwrap();
    let shown = git(&ws.root)
        .args(["show", &format!("{branch}:f.txt")])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(shown.stdout).unwrap(), other);
}

#[test]
fn only_reading_swarms_run_without_consent() {
    let task = |role| json!([{"id": "a", "task": "x", "role": role}]);
    let (ws, model) = swarm(task("edit"), vec![]);
    assert!(!ws.run(&[]).status.success());
    assert!(!model.requests().iter().any(is_subagent));

    let (ws, model) = swarm(task("explore"), vec![]);
    assert!(ws.run(&[]).status.success());
    let requests = model.requests();
    let agent = requests.iter().find(|r| is_subagent(r)).unwrap();
    let tools: Vec<&str> = agent["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(tools.contains(&"grep"));
    assert!(!tools.contains(&"write_file") && !tools.contains(&"bash"));
}

#[test]
#[cfg(unix)]
fn cancelling_stops_the_whole_swarm() {
    let marker =
        |id: &str| format!("touch \"$HOME/started-{id}\"; sleep 3; touch \"$HOME/orphan\"");
    let (ws, _model) = swarm(
        json!([{"id": "a", "task": "x"}, {"id": "b", "task": "y"}]),
        vec![
            (
                "a",
                vec![
                    write("w.txt", "x"),
                    call("bash", json!({"cmd": marker("a")})),
                ],
            ),
            ("b", vec![call("bash", json!({"cmd": marker("b")}))]),
        ],
    );
    let mut child = ws.helix(&["--yes"]).spawn().unwrap();
    wait_for(&ws.home.join("started-a"), &mut child);
    wait_for(&ws.home.join("started-b"), &mut child);
    let pid = child.id().to_string();
    Command::new("kill").args(["-INT", &pid]).status().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(text(&output).contains("partial work"), "{}", text(&output));
    std::thread::sleep(Duration::from_millis(3_500));
    assert!(!ws.home.join("orphan").exists());
    assert!(!ws.exists("w.txt"));
}

#[test]
fn an_overloaded_provider_is_asked_again_but_not_forever() {
    let (ws, model) = local(vec![Overloaded, Overloaded, Text("made it")], "");
    let output = ws.run(&["--yes"]);
    assert!(output.status.success() && text(&output).contains("made it"));
    assert_eq!(model.main_requests().len(), 3);

    let (ws, model) = local((0..9).map(|_| Overloaded).collect(), "");
    let output = ws.run(&["--yes"]);
    assert!(!output.status.success() && text(&output).contains("503"));
    assert_eq!(model.main_requests().len(), 4);
}

// ── Verification ────────────────────────────────

const PY_TEST: &str = "import unittest\nfrom calc import add\nclass T(unittest.TestCase):\n    def test_add(self): self.assertEqual(add(1, 2), 3)\n";

#[test]
fn the_projects_tests_decide_whether_work_is_done() {
    let (ws, model) = local(
        vec![
            write("calc.py", "def add(a, b): return a - b\n"),
            call(
                "bash",
                json!({"cmd": shell(
                    "echo 'echo tests passed' > test.sh; sh test.sh",
                    "echo echo tests passed> test.bat& test.bat",
                )}),
            ),
            Text("all done"),
            write("calc.py", "def add(a, b): return a + b\n"),
            Text("fixed"),
        ],
        "",
    );
    ws.write("test_calc.py", PY_TEST);
    let trajectory = ws.home.join("t.json");
    let output = ws.run(&["--yes", "--output-trajectory", trajectory.to_str().unwrap()]);
    let requests = model.main_requests();
    assert_eq!(requests.len(), 5, "{}", text(&output));
    let told = requests[3]["messages"].to_string();
    assert!(
        told.contains("AssertionError") && told.contains(&format!("{PYTHON} -m unittest")),
        "{told}"
    );
    let t: Value = serde_json::from_slice(&std::fs::read(trajectory).unwrap()).unwrap();
    assert_eq!(t["verification"], "passed");

    // Without consent to run commands nothing is executed, and the result says so.
    let (ws, model) = local(
        vec![write("calc.py", "x = 1\n")],
        "[permissions]\nallow = [\"write_file\"]",
    );
    ws.write("test_calc.py", PY_TEST);
    let output = ws.run(&[]);
    assert_eq!(model.main_requests().len(), 2);
    assert!(text(&output).contains("not tested"));
}

#[test]
fn compiler_errors_follow_the_edit_that_caused_them() {
    let (ws, model) = local(
        vec![write("src/lib.rs", "pub fn f() -> u8 { \"x\" }\n")],
        "",
    );
    ws.write(
        "Cargo.toml",
        "[package]\nname = \"tiny\"\nedition = \"2021\"\n",
    );
    ws.run(&["--yes", "--no-verify"]);
    let result = model.last_result();
    assert!(
        result.contains("cargo check reports problems") && result.contains("error[E0308]"),
        "{result}"
    );
}

#[test]
fn a_missing_image_is_an_error_and_helix_ends() {
    let (ws, model) = local(vec![], "");
    let out = ws.run(&["--yes", "--image", "missing.png"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("missing.png"), "{}", text(&out));
    assert!(model.requests().is_empty());
}

// ── Model protocol ──────────────────────────────

#[test]
fn system_prompt_is_stable_and_includes_project_instructions() {
    let (ws, model) = local(vec![call("list_dir", json!({"path": "."}))], "");
    ws.write("AGENTS.md", "Always use tabs.\n");
    ws.run(&["--yes"]);
    let requests = model.main_requests();
    let system = |i: usize| requests[i]["messages"][0]["content"].as_str().unwrap();
    assert_eq!(system(0), system(1));
    assert!(system(0).contains("Always use tabs."));
    assert!(!system(0).contains("Current time"));
    let user = requests[0]["messages"][1]["content"].as_str().unwrap();
    assert!(user.starts_with("fix it") && user.contains("Current time"));
    assert!(!Value::from(requests).to_string().contains("\"_input\""));
}

#[test]
fn rejected_optional_fields_and_cut_off_answers_are_handled() {
    let (ws, model) = local(
        vec![
            BadRequest("Unknown parameter: stream_options"),
            Unprocessable("Extra inputs are not permitted: temperature"),
            CutOff("first half, "),
            Text("second half"),
        ],
        "",
    );
    let trajectory = ws.home.join("t.json");
    let out = ws.run(&["--yes", "--output-trajectory", trajectory.to_str().unwrap()]);
    assert!(out.status.success(), "{}", text(&out));
    let requests = model.main_requests();
    assert!(requests[0].get("stream_options").is_some());
    assert!(requests[1].get("stream_options").is_none());

    let t: Value = serde_json::from_slice(&std::fs::read(trajectory).unwrap()).unwrap();
    let answer = t["history"].as_array().unwrap().last().unwrap();
    assert_eq!(answer["content"], "first half, second half");
    assert_eq!(t["usage"]["input"], 200);
}

#[test]
fn unverified_edits_are_questioned_once() {
    let edit = || call("write_file", json!({"path": "a.py", "content": "x = 1\n"}));
    let (ws, model) = local(
        vec![
            edit(),
            Text("all done"),
            call(
                "bash",
                json!({"cmd": format!("{PYTHON} -m py_compile a.py")}),
            ),
        ],
        "",
    );
    let trajectory = ws.home.join("t.json");
    ws.run(&["--yes", "--output-trajectory", trajectory.to_str().unwrap()]);
    assert_eq!(model.main_requests().len(), 4);
    let t: Value = serde_json::from_slice(&std::fs::read(trajectory).unwrap()).unwrap();
    assert_eq!(t["verification"], "passed");

    let (ws, model) = local(vec![edit()], "");
    ws.run(&["--yes"]);
    assert_eq!(model.main_requests().len(), 3, "asked once, not forever");
}

#[test]
fn long_sessions_are_summarized_within_the_window() {
    let mut script: Vec<Reply> = (0..12)
        .map(|_| {
            let cmd = shell("seq 1 1500", "for /l %i in (1,1,1500) do @echo %i");
            call("bash", json!({ "cmd": cmd }))
        })
        .collect();
    script.push(Text("finished"));
    let (ws, model) = local(script, "");
    let out = ws.run(&["--yes", "--context-window", "12000"]);
    assert!(out.status.success(), "{}", text(&out));
    let last = model.main_requests().pop().unwrap()["messages"].to_string();
    assert!(last.contains("were omitted") && last.contains("SIDE ANSWER"));
    assert!(last.contains("fix it"), "the request must survive");
}

// ── Privacy ─────────────────────────────────────

#[test]
#[cfg(unix)]
fn state_files_are_private_and_redacted() {
    use std::os::unix::fs::PermissionsExt;
    let key = "sk-proj-abcdefghijklmnopqrstuvwxyz";
    let (ws, _model) = local(
        vec![call("bash", json!({"cmd": format!("echo {key}")}))],
        "",
    );
    let config = ws.config_path();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o664)).unwrap();
    assert!(ws.run(&["--yes"]).status.success());

    let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&config), 0o600);
    let mut logs = 0;
    let mut dirs = vec![ws.home.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                logs += 1;
                assert_eq!(mode(&path), 0o600);
                let log = std::fs::read_to_string(&path).unwrap();
                assert!(log.contains("[REDACTED") && !log.contains(key));
            }
        }
    }
    assert_eq!(logs, 1);
}
