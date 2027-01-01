use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;

use super::confine;
use super::worktree::{self, MergeReport, Worktree};

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    #[default]
    Local,
    Docker,
    Wasm,
    SSH,
    Worktree,
}

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// The command was killed because it ran too long; output is partial.
    pub timed_out: bool,
}

pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// Explicit opt-in (`--allow-outside-workspace`) letting file tools leave the workspace in local
/// mode, e.g. in a disposable benchmark container. Never applies to the Docker or Wasm sandbox,
/// and is unrelated to skipping approval prompts.
static ALLOW_OUTSIDE_WORKSPACE: AtomicBool = AtomicBool::new(false);

pub fn set_allow_outside_workspace(allow: bool) {
    ALLOW_OUTSIDE_WORKSPACE.store(allow, Ordering::SeqCst);
}

pub fn allows_outside_workspace() -> bool {
    ALLOW_OUTSIDE_WORKSPACE.load(Ordering::SeqCst)
}

#[async_trait]
pub trait SandboxBackend: Send + Sync {
    async fn execute_with_timeout(&self, cmd: &str, timeout: Duration) -> Result<CommandResult>;
    async fn execute_command(&self, cmd: &str) -> Result<CommandResult> {
        self.execute_with_timeout(cmd, DEFAULT_COMMAND_TIMEOUT)
            .await
    }
    async fn read_file(&self, path: &str) -> Result<String>;
    async fn read_bytes(&self, path: &str) -> Result<Vec<u8>>;
    async fn write_file(&self, path: &str, content: &str) -> Result<()>;
    async fn list_dir(&self, path: &str, max_depth: usize) -> Result<String>;
}

// ──────────────────────────────────────────────
// Local Host Sandbox
// ──────────────────────────────────────────────

pub struct LocalSandbox {
    pub base_dir: PathBuf,
    /// Extra environment for commands.
    env: Vec<(&'static str, PathBuf)>,
}

impl LocalSandbox {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            env: Vec::new(),
        }
    }

    fn resolve(&self, path: &str) -> Result<PathBuf> {
        if ALLOW_OUTSIDE_WORKSPACE.load(Ordering::SeqCst) {
            return Ok(self.base_dir.join(path));
        }
        resolve_and_validate_path(&self.base_dir, path)
    }
}

#[async_trait]
impl SandboxBackend for LocalSandbox {
    async fn execute_with_timeout(&self, cmd: &str, timeout: Duration) -> Result<CommandResult> {
        #[cfg(windows)]
        let mut command = {
            // cmd.exe has its own quoting rules, so pass the text unchanged.
            let mut command = Command::new("cmd");
            command.raw_arg(format!("/d /s /c \"{cmd}\""));
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sh");
            command.arg("-c").arg(cmd);
            command
        };
        command.current_dir(plain(self.base_dir.clone()));
        worktree::ignore_outer_repository(command.as_std_mut());
        // Python trusts a bytecode file if the source has the same size and second of change, which
        // edits by an agent can easily have.
        command.env("PYTHONDONTWRITEBYTECODE", "1");
        command.envs(self.env.iter().map(|(key, value)| (key, value)));
        let bounds = super::process::Bounds {
            dir: self.base_dir.clone(),
            extra: self.env.iter().map(|(_, dir)| dir.clone()).collect(),
        };
        let mut result = super::process::run(command, timeout, Some(bounds)).await?;
        if result.exit_code != 0 && confine::is_active() && confine::looks_blocked(&result.stderr) {
            result.stderr = format!("{}\n{}\n", result.stderr.trim_end(), confine::HINT);
        }
        Ok(result)
    }

    async fn read_file(&self, path: &str) -> Result<String> {
        let real_path = self.resolve(path)?;
        let content = tokio::fs::read_to_string(&real_path)
            .await
            .map_err(|e| anyhow::anyhow!("Cannot read file '{}': {}", path, e))?;
        Ok(content)
    }

    async fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let real_path = self.resolve(path)?;
        let bytes = tokio::fs::read(&real_path)
            .await
            .map_err(|e| anyhow::anyhow!("Cannot read binary file '{}': {}", path, e))?;
        Ok(bytes)
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<()> {
        let real_path = self.resolve(path)?;
        if let Some(parent) = real_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(real_path, content).await?;
        Ok(())
    }

    async fn list_dir(&self, path: &str, max_depth: usize) -> Result<String> {
        let real_path = self.resolve(path)?;
        let mut out = String::new();
        list_dir_recursive(&real_path, 0, max_depth, &mut out)?;
        Ok(out)
    }
}

// ──────────────────────────────────────────────
// Docker Container Sandbox (one container per Helix process)
// ──────────────────────────────────────────────

/// The `docker start` process that keeps this process's sandbox container alive.
static CONTAINER: tokio::sync::Mutex<Option<std::process::Child>> =
    tokio::sync::Mutex::const_new(None);

fn container_is_running(name: &str) -> bool {
    std::process::Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", name])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "true")
}

pub struct DockerSandbox {
    container_workspace: String,
}

impl Default for DockerSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl DockerSandbox {
    pub fn new() -> Self {
        Self {
            container_workspace: "/workspace".to_string(),
        }
    }

    fn get_container_name(&self) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let current_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let mut hasher = DefaultHasher::new();
        current_dir.hash(&mut hasher);
        format!("helix-sandbox-{}-{}", hasher.finish(), std::process::id())
    }

    async fn ensure_container_running(&self, container_name: &str) -> Result<()> {
        // Held while starting, so parallel tool calls do not start the container twice.
        let mut container = CONTAINER.lock().await;
        if !container_is_running(container_name) {
            // Container not running or doesn't exist. Clean up just in case.
            let _ = std::process::Command::new("docker")
                .arg("rm")
                .arg("-f")
                .arg(container_name)
                .output();

            let current_dir =
                std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
            let current_dir_str = current_dir.to_string_lossy().into_owned();

            let uid = std::process::Command::new("id")
                .arg("-u")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "1000".to_string());
            let gid = std::process::Command::new("id")
                .arg("-g")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "1000".to_string());

            let mut start_cmd = std::process::Command::new("docker");
            start_cmd
                .arg("create")
                .arg("-i")
                .arg("--name")
                .arg(container_name)
                .arg("--rm")
                .arg("--memory")
                .arg("512m")
                .arg("--cpus")
                .arg("1.0");

            start_cmd
                .arg("-v")
                .arg(format!("{}:/workspace", current_dir_str));

            if !cfg!(target_os = "windows") {
                start_cmd.arg("--user").arg(format!("{}:{}", uid, gid));
            }

            // `cat` runs until its stdin closes. Helix holds the other end, so the container stops
            // and is removed when Helix exits, even if Helix is killed.
            start_cmd.arg("rust:latest").arg("cat");

            let output = start_cmd.output();
            match output {
                Ok(out) if out.status.success() => {
                    let mut start = std::process::Command::new("docker");
                    start
                        .args(["start", "--attach", "--interactive"])
                        .arg(container_name)
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                    // Its own process group, so Ctrl+C in the terminal does not reach it.
                    #[cfg(unix)]
                    std::os::unix::process::CommandExt::process_group(&mut start, 0);
                    let mut child = start.spawn()?;
                    let mut running = false;
                    for _ in 0..100 {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        running = container_is_running(container_name);
                        if running || child.try_wait()?.is_some() {
                            break;
                        }
                    }
                    if !running {
                        let _ = std::process::Command::new("docker")
                            .args(["rm", "-f", container_name])
                            .output();
                        anyhow::bail!("The Docker sandbox container did not start");
                    }
                    *container = Some(child);
                }
                Ok(out) => {
                    let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    anyhow::bail!("Failed to create the Docker sandbox container: {}", err_msg);
                }
                Err(e) => {
                    anyhow::bail!("Failed to run docker: {}", e);
                }
            }
        }
        Ok(())
    }

    fn translate_path(&self, path: &str) -> Result<PathBuf> {
        let current_dir = std::env::current_dir()?;
        let target = Path::new(path);

        if target.is_absolute() && target.starts_with(&current_dir) {
            return resolve_and_validate_path(&current_dir, path);
        }

        let path_str = path.replace('\\', "/");
        let path_to_validate = if path_str.starts_with(&self.container_workspace) {
            path_str
                .strip_prefix(&self.container_workspace)
                .unwrap_or(&path_str)
                .to_string()
        } else if path_str.starts_with('/') {
            path_str.strip_prefix('/').unwrap_or(&path_str).to_string()
        } else {
            path.to_string()
        };

        let path_to_validate = path_to_validate.trim_start_matches('/').to_string();
        resolve_and_validate_path(&current_dir, &path_to_validate)
    }
}

#[async_trait]
impl SandboxBackend for DockerSandbox {
    async fn execute_with_timeout(&self, cmd: &str, timeout: Duration) -> Result<CommandResult> {
        let container_name = self.get_container_name();
        self.ensure_container_running(&container_name).await?;

        // The command sits on its own line so a trailing comment or heredoc stays intact.
        // Shell state lives in the container's /tmp, never in the user's workspace.
        // Construct wrapper to persist environment variables and directory state
        let wrapper = format!(
            "if [ -f /tmp/.helix_cwd ]; then cd \"$(cat /tmp/.helix_cwd)\" || cd /workspace; else cd /workspace; fi\n\
             if [ -f /tmp/.helix_env ]; then . /tmp/.helix_env; fi\n\
             {}\n\
             status=$?\n\
             pwd > /tmp/.helix_cwd\n\
             export -p > /tmp/.helix_env\n\
             exit $status",
            cmd
        );

        // `timeout` runs inside the container because killing `docker exec` on the host would
        // leave the command running there.
        let mut exec_cmd = Command::new("docker");
        exec_cmd
            .arg("exec")
            .arg(&container_name)
            .args(["timeout", "-k", "5"])
            .arg(timeout.as_secs().max(1).to_string())
            .args(["sh", "-c"])
            .arg(&wrapper);

        let mut result =
            super::process::run(exec_cmd, timeout + Duration::from_secs(10), None).await?;
        result.timed_out |= result.exit_code == 124;
        Ok(result)
    }

    async fn read_file(&self, path: &str) -> Result<String> {
        let real_path = self.translate_path(path)?;
        let content = tokio::fs::read_to_string(real_path)
            .await
            .map_err(|e| anyhow::anyhow!("Cannot read file '{}' in sandbox: {}", path, e))?;
        Ok(content)
    }

    async fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let real_path = self.translate_path(path)?;
        let bytes = tokio::fs::read(real_path)
            .await
            .map_err(|e| anyhow::anyhow!("Cannot read binary file '{}' in sandbox: {}", path, e))?;
        Ok(bytes)
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<()> {
        let real_path = self.translate_path(path)?;
        if let Some(parent) = real_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(real_path, content).await?;
        Ok(())
    }

    async fn list_dir(&self, path: &str, max_depth: usize) -> Result<String> {
        let real_path = self.translate_path(path)?;
        let mut out = String::new();
        list_dir_recursive(&real_path, 0, max_depth, &mut out)?;
        Ok(out)
    }
}

// ──────────────────────────────────────────────
// WASM Container Sandbox (Secure Guest VM)
// ──────────────────────────────────────────────

pub struct WasmSandbox {
    jail_dir: PathBuf,
}

impl Default for WasmSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmSandbox {
    pub fn new() -> Self {
        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let jail_dir = current_dir.join("wasm_jail");
        Self { jail_dir }
    }

    fn translate_path(&self, path: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.jail_dir)?;
        let path_str = path.replace('\\', "/");
        let path_to_validate = if path_str.starts_with('/') {
            path_str.trim_start_matches('/').to_string()
        } else {
            path.to_string()
        };
        resolve_and_validate_path(&self.jail_dir, &path_to_validate)
    }
}

#[async_trait]
impl SandboxBackend for WasmSandbox {
    async fn execute_with_timeout(&self, cmd: &str, _timeout: Duration) -> Result<CommandResult> {
        // Bounded by fuel rather than wall-clock time.
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if parts.is_empty() {
            anyhow::bail!("No WASM program specified");
        }

        let wasm_file = parts[0];
        let args = parts[1..]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>();

        let real_wasm_path = self.translate_path(wasm_file)?;
        if !real_wasm_path.exists() {
            anyhow::bail!("WASM file '{}' not found in sandbox jail", wasm_file);
        }

        let wasm_bytes = tokio::fs::read(&real_wasm_path).await?;
        let jail_dir_clone = self.jail_dir.clone();

        tokio::task::spawn_blocking(move || -> Result<CommandResult> {
            let mut config = wasmi::Config::default();
            config.consume_fuel(true);
            let engine = wasmi::Engine::new(&config);
            let module = wasmi::Module::new(&engine, &mut &wasm_bytes[..])
                .map_err(|e| anyhow::anyhow!("Failed to compile WASM module: {}", e))?;

            let stdout_pipe = wasi_common::pipe::WritePipe::new_in_memory();
            let stderr_pipe = wasi_common::pipe::WritePipe::new_in_memory();

            let dir =
                wasmi_wasi::Dir::open_ambient_dir(&jail_dir_clone, wasmi_wasi::ambient_authority())
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to open jail directory for WASM: {}", e)
                    })?;

            let mut wasi_builder = wasmi_wasi::WasiCtxBuilder::new()
                .stdout(Box::new(stdout_pipe.clone()))
                .stderr(Box::new(stderr_pipe.clone()))
                .preopened_dir(dir, ".")?;

            for arg in args {
                wasi_builder = wasi_builder.arg(&arg)?;
            }

            let wasi_ctx = wasi_builder.build();
            let mut store = wasmi::Store::new(&engine, wasi_ctx);
            store.add_fuel(50_000_000).unwrap();

            let mut linker = wasmi::Linker::<wasmi_wasi::WasiCtx>::new(&engine);
            wasmi_wasi::add_to_linker(&mut linker, |ctx| ctx)?;

            let instance = linker.instantiate(&mut store, &module)?.start(&mut store)?;

            let run_result = if let Ok(func) = instance.get_typed_func::<(), ()>(&store, "_start") {
                func.call(&mut store, ())
            } else if let Ok(func) = instance.get_typed_func::<(), ()>(&store, "main") {
                func.call(&mut store, ())
            } else {
                let mut executed = false;
                let mut last_res = Ok(());
                for export in module.exports() {
                    if !matches!(export.ty(), wasmi::ExternType::Func(_)) {
                        continue;
                    }
                    if let Ok(func) = instance.get_typed_func::<(), ()>(&store, export.name()) {
                        last_res = func.call(&mut store, ());
                        executed = true;
                        break;
                    }
                }
                if !executed {
                    anyhow::bail!("No executable parameterless function found in WASM module");
                }
                last_res
            };

            drop(store);
            let stdout_bytes = stdout_pipe
                .try_into_inner()
                .map(|p| p.into_inner())
                .unwrap_or_default();
            let stderr_bytes = stderr_pipe
                .try_into_inner()
                .map(|p| p.into_inner())
                .unwrap_or_default();

            let stdout_str = String::from_utf8_lossy(&stdout_bytes).into_owned();
            let stderr_str = String::from_utf8_lossy(&stderr_bytes).into_owned();

            match run_result {
                Ok(_) => Ok(CommandResult {
                    exit_code: 0,
                    stdout: stdout_str,
                    stderr: stderr_str,
                    timed_out: false,
                }),
                Err(e) => {
                    let err_str = e.to_string();
                    let exit_code = if err_str.contains("out of fuel") {
                        -2
                    } else {
                        -1
                    };
                    Ok(CommandResult {
                        exit_code,
                        stdout: stdout_str,
                        stderr: format!("WASM Execution Error: {}\n{}", err_str, stderr_str),
                        timed_out: false,
                    })
                }
            }
        })
        .await?
    }

    async fn read_file(&self, path: &str) -> Result<String> {
        let real_path = self.translate_path(path)?;
        let content = tokio::fs::read_to_string(real_path).await?;
        Ok(content)
    }

    async fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let real_path = self.translate_path(path)?;
        let bytes = tokio::fs::read(real_path).await?;
        Ok(bytes)
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<()> {
        let real_path = self.translate_path(path)?;
        if let Some(parent) = real_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(real_path, content).await?;
        Ok(())
    }

    async fn list_dir(&self, path: &str, max_depth: usize) -> Result<String> {
        let real_path = self.translate_path(path)?;
        let mut out = String::new();
        list_dir_recursive(&real_path, 0, max_depth, &mut out)?;
        Ok(out)
    }
}

// ──────────────────────────────────────────────
// Shared Dynamic Sandbox Dispatcher
// ──────────────────────────────────────────────

#[derive(Clone)]
pub struct SharedSandbox {
    mode: Arc<std::sync::RwLock<SandboxMode>>,
    original_dir: PathBuf,
    worktree: Arc<tokio::sync::Mutex<Option<Worktree>>>,
    /// Copies handed to subagents that have not finished yet.
    forks: Arc<std::sync::Mutex<Vec<SharedSandbox>>>,
    /// Held while files move between a worktree and the directory it was made from, so that no
    /// copy starts from a half-merged state.
    transfer: Arc<std::sync::Mutex<()>>,
    /// Compiled dependencies that worktrees may share.
    cargo_build_dir: Option<PathBuf>,
}

/// The cargo build directory of `dir`, if it is the root of a Rust workspace.
fn cargo_build_dir(dir: &Path) -> Option<PathBuf> {
    let configured = ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    (!configured && dir.join("Cargo.lock").is_file()).then(|| dir.join("target"))
}

impl SharedSandbox {
    pub fn new(mode: SandboxMode) -> Self {
        let original_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new_with_dir(mode, original_dir)
    }

    pub fn new_with_dir(mode: SandboxMode, original_dir: PathBuf) -> Self {
        Self {
            mode: Arc::new(std::sync::RwLock::new(mode)),
            cargo_build_dir: cargo_build_dir(&original_dir),
            original_dir,
            worktree: Arc::default(),
            forks: Arc::default(),
            transfer: Arc::default(),
        }
    }

    /// An isolated copy for a subagent, merged back into this sandbox by [`Self::merge`].
    /// `None` if that is not possible here (no git repository, Docker, Wasm).
    pub async fn fork(&self) -> Result<Option<Self>> {
        let base = match self.get_mode() {
            SandboxMode::Local => self.original_dir.clone(),
            SandboxMode::Worktree => self.ensure_worktree().await?,
            _ => return Ok(None),
        };
        if !worktree::is_supported(&base) {
            return Ok(None);
        }
        let mut fork = Self::new_with_dir(SandboxMode::Worktree, base);
        fork.transfer = self.transfer.clone();
        fork.cargo_build_dir = self.cargo_build_dir.clone();
        self.lock_forks().push(fork.clone());
        Ok(Some(fork))
    }

    fn lock_forks(&self) -> std::sync::MutexGuard<'_, Vec<SharedSandbox>> {
        self.forks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Finish a fork: apply its changes here, or set them aside if its agent failed.
    pub async fn merge(&self, fork: &SharedSandbox, success: bool) -> Result<MergeReport> {
        let mut report = fork.finish_worktree(success).await;
        self.lock_forks()
            .retain(|f| !Arc::ptr_eq(&f.worktree, &fork.worktree));
        if let Ok(report) = &mut report
            && let Some(worktree) = &mut *self.worktree.lock().await
        {
            worktree.adopt_ignored(std::mem::take(&mut report.ignored));
        }
        report
    }

    pub fn set_mode(&self, mode: SandboxMode) {
        if let Ok(mut w) = self.mode.write() {
            *w = mode;
        }
    }

    pub fn get_mode(&self) -> SandboxMode {
        self.mode.read().map(|r| *r).unwrap_or(SandboxMode::Local)
    }

    /// Directory the current mode works in, without creating a worktree just to read.
    async fn root(&self) -> PathBuf {
        match self.get_mode() {
            SandboxMode::Worktree => match &*self.worktree.lock().await {
                Some(worktree) => worktree.path(),
                None => self.original_dir.clone(),
            },
            SandboxMode::Wasm => WasmSandbox::new().jail_dir,
            _ => self.original_dir.clone(),
        }
    }

    /// Resolve a path for a read-only host-side tool. Returns `(workspace root, target)`.
    pub async fn resolve(&self, path: &str) -> Result<(PathBuf, PathBuf)> {
        let target = match self.get_mode() {
            SandboxMode::Local => LocalSandbox::new(self.original_dir.clone()).resolve(path)?,
            SandboxMode::Worktree => {
                LocalSandbox::new(self.root().await).resolve(&self.relocate(path))?
            }
            SandboxMode::Docker => DockerSandbox::new().translate_path(path)?,
            SandboxMode::Wasm => WasmSandbox::new().translate_path(path)?,
            SandboxMode::SSH => anyhow::bail!("SSH sandbox mode is not implemented yet"),
        };
        let root = self.root().await;
        Ok((plain(root.canonicalize().unwrap_or(root)), target))
    }

    /// The directory whose files the user sees change.
    pub fn original_dir(&self) -> &Path {
        &self.original_dir
    }

    /// Absolute paths into the user's checkout mean the same file in the worktree.
    fn relocate(&self, path: &str) -> String {
        match Path::new(path).strip_prefix(&self.original_dir) {
            Ok(rest) if rest.as_os_str().is_empty() => ".".to_string(),
            Ok(rest) => rest.to_string_lossy().into_owned(),
            Err(_) => path.to_string(),
        }
    }

    async fn ensure_worktree(&self) -> Result<PathBuf> {
        let slot = self.worktree.clone();
        let original = self.original_dir.clone();
        let transfer = self.transfer.clone();
        // The slot is filled inside the task, so a cancelled turn still knows its worktree.
        tokio::task::spawn_blocking(move || {
            let mut slot = slot.blocking_lock();
            if let Some(worktree) = &*slot {
                return Ok(worktree.path());
            }
            let _transfer = transfer.lock().unwrap_or_else(|e| e.into_inner());
            // No silent fallback: running unisolated must be the user's decision.
            let worktree = Worktree::create(&original)?;
            let path = worktree.path();
            super::policy::register_workspace_copy(path.clone());
            *slot = Some(worktree);
            Ok(path)
        })
        .await?
    }

    async fn finish_worktree(&self, success: bool) -> Result<MergeReport> {
        let Some(worktree) = self.worktree.lock().await.take() else {
            return Ok(MergeReport::default());
        };
        let transfer = self.transfer.clone();
        tokio::task::spawn_blocking(move || {
            let _transfer = transfer.lock().unwrap_or_else(|e| e.into_inner());
            worktree.finish(success)
        })
        .await?
    }

    /// Merge (or set aside) the turn's worktree. Returns a message the user should see.
    pub async fn finish_turn(&self, success: bool) -> Result<Option<String>> {
        // Subagents that were still working when the turn was cancelled.
        let forks = std::mem::take(&mut *self.lock_forks());
        let mut messages = Vec::new();
        let mut failed = false;
        // A problem with one copy must not make the work in the others go unnoticed.
        let mut note = |result: Result<MergeReport>| match result {
            Ok(report) => messages.extend(report.message()),
            Err(e) => {
                failed = true;
                messages.push(format!("{e:#}"));
            }
        };
        for fork in forks {
            note(fork.finish_worktree(false).await);
        }
        note(self.finish_worktree(success).await);
        let messages = messages.join("\n");
        if failed {
            anyhow::bail!(messages);
        }
        Ok((!messages.is_empty()).then_some(messages))
    }

    fn in_worktree(&self, path: PathBuf) -> LocalSandbox {
        if let Some(dir) = &self.cargo_build_dir {
            let _ = std::fs::create_dir_all(dir); // only existing directories can be made writable
        }
        let mut local = LocalSandbox::new(path);
        // Dependencies are compiled once and shared; the results stay in the worktree.
        local.env.extend(
            self.cargo_build_dir
                .clone()
                .map(|dir| ("CARGO_BUILD_BUILD_DIR", dir)),
        );
        local
    }

    /// Run a command at the top of the workspace, wherever earlier commands left the shell.
    pub async fn run_at_root(&self, cmd: &str, timeout: Duration) -> Result<CommandResult> {
        if self.get_mode() == SandboxMode::Docker {
            let cmd = format!("(cd /workspace && {cmd}\n)");
            return self.execute_with_timeout(&cmd, timeout).await;
        }
        self.execute_with_timeout(cmd, timeout).await
    }

    /// Backend for the current mode. `writes` decides whether a worktree is created.
    async fn backend(&self, writes: bool) -> Result<Box<dyn SandboxBackend>> {
        Ok(match self.get_mode() {
            SandboxMode::Local => Box::new(LocalSandbox::new(self.original_dir.clone())),
            SandboxMode::Worktree if writes => {
                Box::new(self.in_worktree(self.ensure_worktree().await?))
            }
            SandboxMode::Worktree => Box::new(LocalSandbox::new(self.root().await)),
            SandboxMode::Docker => Box::new(DockerSandbox::new()),
            SandboxMode::Wasm => Box::new(WasmSandbox::new()),
            SandboxMode::SSH => anyhow::bail!("SSH sandbox mode is not implemented yet"),
        })
    }

    fn map_path(&self, path: &str) -> String {
        if self.get_mode() == SandboxMode::Worktree {
            self.relocate(path)
        } else {
            path.to_string()
        }
    }
}

#[async_trait]
impl SandboxBackend for SharedSandbox {
    async fn execute_with_timeout(&self, cmd: &str, timeout: Duration) -> Result<CommandResult> {
        let backend = self.backend(true).await?;
        backend.execute_with_timeout(cmd, timeout).await
    }

    async fn read_file(&self, path: &str) -> Result<String> {
        let backend = self.backend(false).await?;
        backend.read_file(&self.map_path(path)).await
    }

    async fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let backend = self.backend(false).await?;
        backend.read_bytes(&self.map_path(path)).await
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<()> {
        let backend = self.backend(true).await?;
        let path = self.map_path(path);
        if self.get_mode() == SandboxMode::Worktree
            && let Some(worktree) = &mut *self.worktree.lock().await
            && let Ok(target) = resolve_and_validate_path(&worktree.path(), &path)
        {
            worktree.remember_ignored(&target);
        }
        backend.write_file(&path, content).await
    }

    async fn list_dir(&self, path: &str, max_depth: usize) -> Result<String> {
        let backend = self.backend(false).await?;
        backend.list_dir(&self.map_path(path), max_depth).await
    }
}

/// Windows writes canonical paths as `\\?\C:\...`, which `cmd.exe` cannot start in and which never
/// compares equal to the usual form.
pub(super) fn plain(path: PathBuf) -> PathBuf {
    match path.to_string_lossy().strip_prefix(r"\\?\") {
        Some(rest) if cfg!(windows) && !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

/// Resolve `user_path` inside `base_dir`, following symlinks, and refuse anything outside it.
/// This is containment, not consent: no approval setting relaxes it.
pub fn resolve_and_validate_path(base_dir: &Path, user_path: &str) -> Result<PathBuf> {
    let raw_path = base_dir.join(user_path);
    // Normalize path by resolving components
    let mut normalized = PathBuf::new();
    for component in raw_path.components() {
        match component {
            std::path::Component::Prefix(..) => {
                normalized.push(component);
            }
            std::path::Component::RootDir => {
                normalized.push(component);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    anyhow::bail!("Path traversal attempt detected: escaping root");
                }
            }
            std::path::Component::Normal(c) => {
                normalized.push(c);
            }
        }
    }

    // Canonicalize base_dir so symlinks are correctly evaluated
    let canonical_base = base_dir.canonicalize().map_err(|e| {
        anyhow::anyhow!(
            "Failed to canonicalize base directory '{}': {}",
            base_dir.display(),
            e
        )
    })?;

    let canonical_base = plain(canonical_base);

    // Canonicalize target (handling non-existing suffix components)
    let canonical_target = if normalized.exists() {
        normalized.canonicalize()?
    } else {
        // Resolve closest existing ancestor
        let mut ancestor = normalized.as_path();
        while let Some(parent) = ancestor.parent() {
            // Writing through a dangling symlink would create its target, wherever that is.
            if ancestor.symlink_metadata().is_ok() {
                anyhow::bail!("Access denied: '{}' is a broken symlink", user_path);
            }
            if parent.exists() {
                ancestor = parent;
                break;
            }
            ancestor = parent;
        }
        if ancestor.exists() {
            let canon_ancestor = ancestor.canonicalize()?;
            let suffix = normalized.strip_prefix(ancestor).unwrap_or(Path::new(""));
            canon_ancestor.join(suffix)
        } else {
            normalized.clone()
        }
    };

    let canonical_target = plain(canonical_target);

    if !canonical_target.starts_with(&canonical_base) {
        anyhow::bail!(
            "Access denied: path '{}' is outside the workspace root '{}'",
            user_path,
            canonical_base.display()
        );
    }

    Ok(canonical_target)
}

// Helper directory recursion
fn list_dir_recursive(dir: &Path, depth: usize, max_depth: usize, out: &mut String) -> Result<()> {
    let indent = "  ".repeat(depth);
    let entries = std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("Cannot read directory '{}': {}", dir.display(), e))?;
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            out.push_str(&format!("{}📁 {}/\n", indent, name));
            if depth < max_depth {
                let _ = list_dir_recursive(&path, depth + 1, max_depth, out);
            }
        } else {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push_str(&format!("{}📄 {} ({}B)\n", indent, name, size));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_local_sandbox_command() {
        let sandbox = LocalSandbox::new(std::env::current_dir().unwrap());
        let res = sandbox.execute_command("echo 'hello world'").await.unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(res.stdout.contains("hello world"));
    }

    #[tokio::test]
    async fn test_local_sandbox_file_ops() {
        let current_dir = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new().tempdir_in(&current_dir).unwrap();
        let sandbox = LocalSandbox::new(dir.path().to_path_buf());
        let file_path = "test.txt";

        sandbox
            .write_file(file_path, "sandbox test content")
            .await
            .unwrap();
        let content = sandbox.read_file(file_path).await.unwrap();
        assert_eq!(content, "sandbox test content");

        let listing = sandbox.list_dir(".", 1).await.unwrap();
        assert!(listing.contains("test.txt"));
    }

    #[test]
    fn test_docker_sandbox_path_translation() {
        let sandbox = DockerSandbox::new();
        let current_dir = std::env::current_dir().unwrap();

        // Relative path
        let rel = sandbox.translate_path("src/lib.rs").unwrap();
        assert_eq!(rel, current_dir.join("src/lib.rs"));

        // Absolute path within current workspace
        let abs_in = current_dir.join("src/lib.rs");
        let abs_in_str = abs_in.to_str().unwrap();
        let res_in = sandbox.translate_path(abs_in_str).unwrap();
        assert_eq!(res_in, abs_in);

        // Absolute path inside container workspace
        let abs_container = "/workspace/src/lib.rs";
        let res_container = sandbox.translate_path(abs_container).unwrap();
        assert_eq!(res_container, current_dir.join("src/lib.rs"));

        // Absolute path outside current workspace (should be jailed)
        let abs_out = "/etc/passwd";
        let res_out = sandbox.translate_path(abs_out).unwrap();
        assert_eq!(res_out, current_dir.join("etc/passwd"));
    }

    #[tokio::test]
    async fn test_wasm_sandbox_execution() {
        let sandbox = WasmSandbox::new();
        let _ = std::fs::create_dir_all(&sandbox.jail_dir);

        let wasm_bytes = [
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x04, 0x01, 0x60, 0x00, 0x00,
            0x03, 0x02, 0x01, 0x00, 0x07, 0x08, 0x01, 0x04, 0x6d, 0x61, 0x69, 0x6e, 0x00, 0x00,
            0x0a, 0x04, 0x01, 0x02, 0x00, 0x0b,
        ];

        let wasm_file_path = sandbox.jail_dir.join("test_module.wasm");
        tokio::fs::write(&wasm_file_path, wasm_bytes).await.unwrap();

        let res = sandbox.execute_command("test_module.wasm").await.unwrap();
        assert_eq!(res.exit_code, 0);

        let _ = tokio::fs::remove_file(wasm_file_path).await;
    }

    #[tokio::test]
    async fn test_worktree_sandbox_lifecycle() {
        let (_dir, repo) = crate::tools::worktree::tests::repo();
        let sandbox = SharedSandbox::new_with_dir(SandboxMode::Worktree, repo.clone());

        // Absolute paths into the checkout are redirected to the worktree.
        let absolute = repo.join("new.txt");
        let absolute_str = absolute.to_str().unwrap();
        sandbox.write_file(absolute_str, "content").await.unwrap();
        assert!(!absolute.exists());
        assert_eq!(sandbox.read_file("new.txt").await.unwrap(), "content");

        assert_eq!(sandbox.finish_turn(true).await.unwrap(), None);
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "content");
    }

    #[test]
    fn test_containment_ignores_auto_approve() {
        crate::cli::helpers::set_auto_approve(true);
        let dir = tempfile::tempdir().unwrap();
        for path in ["../escaped.txt", "/etc/passwd", "a/../../x"] {
            assert!(resolve_and_validate_path(dir.path(), path).is_err());
        }
        assert!(DockerSandbox::new().translate_path("../x").is_err());
        assert!(resolve_and_validate_path(dir.path(), "new/dir/file.txt").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinks_cannot_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("new"), dir.path().join("dangling"))
            .unwrap();
        assert!(resolve_and_validate_path(dir.path(), "link/file").is_err());
        assert!(resolve_and_validate_path(dir.path(), "dangling").is_err());
    }
}
