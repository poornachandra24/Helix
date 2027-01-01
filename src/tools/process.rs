//! Running shell commands that can always be stopped.
//!
//! Each command gets its own process group. The whole group is killed when the command times out
//! or when the future running it is dropped (Ctrl+C), so nothing keeps working after a cancel.

use super::sandbox::CommandResult;
use anyhow::Result;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Memory ceiling per stream; the middle is dropped beyond this.
const MAX_CAPTURE: usize = 8 * 1024 * 1024;
/// How long to wait for pipes held open by background children once the shell has exited.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Commands that are running now. Locked until a kill is done, so that a command missing from the
/// list has really been stopped.
static RUNNING: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

fn running() -> MutexGuard<'static, BTreeSet<u32>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Kill every running command. Cancelled tasks are cleaned up in the background, which the end of
/// the process would cut short, so call this before exiting.
pub fn kill_all() {
    let mut running = running();
    while let Some(pid) = running.pop_first() {
        kill_group(pid);
    }
}

fn kill_group(pid: u32) {
    // A direct signal: starting a `kill` program could be cut short by the end of this process.
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct GroupKiller(Option<u32>);

impl GroupKiller {
    fn new(pid: Option<u32>) -> Self {
        running().extend(pid);
        Self(pid)
    }

    fn kill(&mut self) {
        // Not in the list: already killed, and the number may belong to another process by now.
        if let Some(pid) = self.0.take() {
            let mut running = running();
            if running.remove(&pid) {
                kill_group(pid);
            }
        }
    }

    /// The command ended by itself.
    fn release(&mut self) {
        if let Some(pid) = self.0.take() {
            running().remove(&pid);
        }
    }
}

impl Drop for GroupKiller {
    fn drop(&mut self) {
        self.kill();
    }
}

type Captured = Arc<Mutex<Vec<u8>>>;

fn capture(
    stream: Option<impl AsyncRead + Unpin + Send + 'static>,
) -> (Captured, tokio::task::JoinHandle<()>) {
    let buffer: Captured = Arc::default();
    let sink = buffer.clone();
    let task = tokio::spawn(async move {
        let Some(mut stream) = stream else { return };
        let mut chunk = vec![0u8; 16 * 1024];
        while let Ok(n) = stream.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let mut buf = sink.lock().unwrap_or_else(|e| e.into_inner());
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > MAX_CAPTURE {
                let keep = MAX_CAPTURE / 4;
                let end = buf.len() - keep;
                buf.drain(keep..end);
            }
        }
    });
    (buffer, task)
}

fn text(buffer: &Captured) -> String {
    String::from_utf8_lossy(&buffer.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
}

/// Where a command may write; see [`super::confine`].
pub struct Bounds {
    pub dir: PathBuf,
    pub extra: Vec<PathBuf>,
}

/// Run `command`, returning whatever it printed even if it had to be killed.
pub async fn run(
    mut command: Command,
    timeout: Duration,
    bounds: Option<Bounds>,
) -> Result<CommandResult> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match &bounds {
        Some(bounds) => super::confine::spawn(&mut command, &bounds.dir, &bounds.extra)?,
        None => command.spawn()?,
    };
    let mut group = GroupKiller::new(child.id());
    let (stdout, out_task) = capture(child.stdout.take());
    let (stderr, err_task) = capture(child.stderr.take());

    let status = tokio::time::timeout(timeout, child.wait()).await;
    let timed_out = status.is_err();
    if timed_out {
        group.kill();
        let _ = child.wait().await;
    } else {
        // The shell finished by itself; leave servers it deliberately put in the background.
        group.release();
    }
    let drain = async {
        let _ = out_task.await;
        let _ = err_task.await;
    };
    let _ = tokio::time::timeout(DRAIN_GRACE, drain).await;

    let exit_code = match status {
        Ok(status) => status?.code().unwrap_or(-1),
        Err(_) => 124,
    };
    Ok(CommandResult {
        exit_code,
        stdout: text(&stdout),
        stderr: text(&stderr),
        timed_out,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, dir: &std::path::Path) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script).current_dir(dir);
        c
    }

    #[tokio::test]
    async fn timeout_kills_grandchildren_and_keeps_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo started; (sleep 1; touch leaked) & wait";
        let res = run(sh(script, dir.path()), Duration::from_millis(300), None)
            .await
            .unwrap();
        assert!(res.timed_out);
        assert_eq!(res.exit_code, 124);
        assert_eq!(res.stdout, "started\n");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!dir.path().join("leaked").exists());
    }

    #[tokio::test]
    async fn dropping_the_future_kills_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let fut = run(
            sh("sleep 1; touch leaked", dir.path()),
            Duration::from_secs(30),
            None,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), fut)
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!dir.path().join("leaked").exists());
    }

    #[tokio::test]
    async fn background_process_does_not_hang_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let res = run(
            sh("sleep 3 & echo ok", dir.path()),
            Duration::from_secs(30),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.stdout, "ok\n");
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
