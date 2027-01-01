//! # Sandboxed Python Execution ("Code Mode") via Pydantic Monty
//!
//! Provides the [`MontyPythonTool`] (`run_python`), running a restricted subset of Python
//! inside Monty's pure-Rust bytecode VM with:
//! - Zero ambient access to the host filesystem, environment variables, or network.
//! - Strict resource limits (wall-clock duration, recursion depth, max suspensions).
//! - Controlled, read-only host callbacks bridged safely through Helix's [`SharedSandbox`]
//!   (`read_file`, `list_dir`) so the LLM can filter, loop, and aggregate workspace data
//!   in a single turn without polluting the context window.

use crate::tools::Tool;
use crate::tools::sandbox::{SandboxBackend, SharedSandbox};
use anyhow::Result;
use async_trait::async_trait;
use monty::{MontyRun, RunProgress};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, PrintWriter,
    ResourceLimits, ResourceTracker,
};
use serde_json::{Value, json};
use std::time::Duration;

const DEFAULT_MAX_DURATION_SECS: u64 = 5;
const MAX_MEMORY: usize = 256 * 1024 * 1024;
const DEFAULT_MAX_RECURSION: usize = 200;
const DEFAULT_MAX_SUSPENSIONS: usize = 64;

pub struct MontyPythonTool {
    sandbox: SharedSandbox,
    max_duration: Duration,
}

impl MontyPythonTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self {
            sandbox,
            max_duration: Duration::from_secs(DEFAULT_MAX_DURATION_SECS),
        }
    }

    #[cfg(test)]
    pub fn with_max_duration(mut self, duration: Duration) -> Self {
        self.max_duration = duration;
        self
    }

    async fn dispatch_host_function(
        &self,
        name: &str,
        args: &monty_types::CallArgs,
    ) -> ExtFunctionResult {
        match name {
            "read_file" => {
                let path = match args
                    .arg(0)
                    .and_then(|v| v.as_str())
                    .or_else(|| args.kwarg("path").and_then(|v| v.as_str()))
                {
                    Some(p) => p.to_string(),
                    None => {
                        return ExtFunctionResult::Error(MontyException::new(
                            ExcType::TypeError,
                            Some("read_file(path) requires a string path".to_string()),
                        ));
                    }
                };
                if let Some(rule) = crate::tools::policy::is_denied("read_file", &path) {
                    return ExtFunctionResult::Error(MontyException::new(
                        ExcType::PermissionError,
                        Some(format!("Blocked by the user's deny rule '{rule}'")),
                    ));
                }
                match self.sandbox.read_file(&path).await {
                    Ok(content) => ExtFunctionResult::Return(MontyObject::string(content)),
                    Err(e) => ExtFunctionResult::Error(MontyException::new(
                        ExcType::OSError,
                        Some(format!("read_file('{}') failed: {}", path, e)),
                    )),
                }
            }
            "list_dir" => {
                let path = args
                    .arg(0)
                    .and_then(|v| v.as_str())
                    .or_else(|| args.kwarg("path").and_then(|v| v.as_str()))
                    .unwrap_or(".")
                    .to_string();
                let max_depth = args
                    .arg(1)
                    .and_then(|v| v.as_int())
                    .or_else(|| args.kwarg("max_depth").and_then(|v| v.as_int()))
                    .unwrap_or(2)
                    .clamp(1, 5) as usize;
                match self.sandbox.list_dir(&path, max_depth).await {
                    Ok(listing) => ExtFunctionResult::Return(MontyObject::string(listing)),
                    Err(e) => ExtFunctionResult::Error(MontyException::new(
                        ExcType::OSError,
                        Some(format!("list_dir('{}') failed: {}", path, e)),
                    )),
                }
            }
            other => ExtFunctionResult::Error(MontyException::new(
                ExcType::NameError,
                Some(format!("Host function '{}' is not permitted", other)),
            )),
        }
    }

    pub async fn execute_python(&self, code: &str) -> Result<String> {
        let input_names = vec!["read_file".to_string(), "list_dir".to_string()];
        let runner = MontyRun::new(
            code.to_owned(),
            "helix_code_mode.py",
            input_names,
            CompileOptions::default(),
        )
        .map_err(|e| anyhow::anyhow!("Python syntax/compile error: {}", e))?;

        let limits = ResourceLimits::default()
            .max_feed_duration(self.max_duration)
            .max_turn_duration(self.max_duration);
        let mut limits = limits;
        // The interpreter shares the memory of Helix.
        limits.max_memory = Some(MAX_MEMORY);
        limits.max_recursion_depth = DEFAULT_MAX_RECURSION;
        limits.max_suspensions = DEFAULT_MAX_SUSPENSIONS;
        let tracker = ResourceTracker::new(limits);

        let inputs = vec![
            MontyObject::function(
                "read_file",
                Some("Read a workspace file as text".to_string()),
            ),
            MontyObject::function(
                "list_dir",
                Some("List directory entries in workspace".to_string()),
            ),
        ];

        let mut stdout_buf = String::new();
        let mut progress = runner
            .start(
                inputs,
                tracker,
                PrintWriter::collect_string(&mut stdout_buf),
            )
            .map_err(|e| anyhow::anyhow!("Python runtime error: {}", e))?;

        let mut suspensions: usize = 0;
        let final_value = loop {
            match progress {
                RunProgress::Complete(val) => break val,
                RunProgress::FunctionCall(call) => {
                    suspensions += 1;
                    if suspensions > DEFAULT_MAX_SUSPENSIONS {
                        anyhow::bail!(
                            "Python execution exceeded max host call suspensions ({})",
                            DEFAULT_MAX_SUSPENSIONS
                        );
                    }
                    let result = self
                        .dispatch_host_function(&call.function_name, &call.args)
                        .await;
                    progress = call
                        .resume(result, PrintWriter::collect_string(&mut stdout_buf))
                        .map_err(|e| anyhow::anyhow!("Python runtime error: {}", e))?;
                }
                RunProgress::OsCall(os_call) => {
                    let err = MontyException::new(
                        ExcType::PermissionError,
                        Some("OS, filesystem, and network syscalls are disabled in Monty sandbox. Use read_file() or list_dir().".to_string()),
                    );
                    progress = os_call
                        .resume(
                            ExtFunctionResult::Error(err),
                            PrintWriter::collect_string(&mut stdout_buf),
                        )
                        .map_err(|e| anyhow::anyhow!("Python runtime error: {}", e))?;
                }
                RunProgress::NameLookup(lookup) => {
                    let err = MontyException::new(
                        ExcType::NameError,
                        Some(format!("name '{}' is not defined", lookup.name)),
                    );
                    progress = lookup
                        .resume(err, PrintWriter::collect_string(&mut stdout_buf))
                        .map_err(|e| anyhow::anyhow!("Python runtime error: {}", e))?;
                }
                RunProgress::ResolveFutures(futures) => {
                    // Fail cleanly if async external futures are ever awaited
                    let results = futures
                        .pending_call_ids()
                        .iter()
                        .map(|id| {
                            (
                                *id,
                                ExtFunctionResult::Error(MontyException::new(
                                    ExcType::NotImplementedError,
                                    Some("Async host futures are not supported yet".to_string()),
                                )),
                            )
                        })
                        .collect();
                    progress = futures
                        .resume(results, PrintWriter::collect_string(&mut stdout_buf))
                        .map_err(|e| anyhow::anyhow!("Python runtime error: {}", e))?;
                }
            }
        };

        let mut parts = Vec::new();
        if !stdout_buf.is_empty() {
            parts.push(stdout_buf.trim_end().to_string());
        }
        let repr = final_value.py_repr();
        if repr != "None" {
            parts.push(format!("=> {}", repr));
        }
        let combined = if parts.is_empty() {
            "(completed with no output)".to_string()
        } else {
            parts.join("\n")
        };
        Ok(crate::tools::output::fit(combined, "PYTHON OUTPUT"))
    }
}

#[async_trait]
impl Tool for MontyPythonTool {
    fn name(&self) -> &str {
        "run_python"
    }

    fn description(&self) -> &str {
        "Execute a fast, sandboxed Python script (via Pydantic Monty) with zero host OS/network access. \
         Ideal for filtering, parsing, math, loops, and chaining read-only workspace helpers in a single turn. \
         Available host helpers: read_file(path) -> str, list_dir(path='.', max_depth=2) -> str. \
         Note: Monty supports a Python subset (no arbitrary third-party pip packages, subprocess, or sockets)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Python code to execute in the Monty sandbox"
                }
            },
            "required": ["code"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let code = args["code"].as_str().unwrap_or("").trim();
        if code.is_empty() {
            anyhow::bail!("'code' parameter is required and must not be empty");
        }
        self.execute_python(code).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::SandboxMode;
    use tempfile::TempDir;

    fn make_tool(dir: &std::path::Path) -> MontyPythonTool {
        MontyPythonTool::new(SharedSandbox::new_with_dir(
            SandboxMode::Local,
            dir.to_path_buf(),
        ))
    }

    #[tokio::test]
    async fn test_monty_basic_python_and_stdout() {
        let dir = TempDir::new().unwrap();
        let tool = make_tool(dir.path());

        let code = r#"
nums = [i * i for i in range(1, 6)]
print(f"squares={nums}")
sum(nums)
"#;
        let out = tool.execute_python(code).await.unwrap();
        assert!(out.contains("squares=[1, 4, 9, 16, 25]"));
        assert!(out.contains("=> 55"));
    }

    #[tokio::test]
    async fn test_monty_timeout_blocks_infinite_loop() {
        let dir = TempDir::new().unwrap();
        let tool = make_tool(dir.path()).with_max_duration(Duration::from_millis(100));

        let err = tool
            .execute_python("while True:\n    pass\n")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.to_lowercase().contains("time")
                || err.to_lowercase().contains("limit")
                || err.to_lowercase().contains("duration")
                || err.to_lowercase().contains("runtime"),
            "unexpected error for timeout: {}",
            err
        );
    }

    #[tokio::test]
    async fn a_script_cannot_use_up_the_memory() {
        let dir = TempDir::new().unwrap();
        // Slow computers must reach the memory limit first.
        let tool = make_tool(dir.path()).with_max_duration(Duration::from_secs(60));
        for code in ["x = 'a' * 10**10", "x = [0]\nwhile True:\n    x = x + x\n"] {
            let error = tool.execute_python(code).await.unwrap_err().to_string();
            assert!(error.to_lowercase().contains("memory"), "{error}");
        }
    }

    #[tokio::test]
    async fn test_monty_isolation_blocks_os_and_imports() {
        let dir = TempDir::new().unwrap();
        let tool = make_tool(dir.path());

        let res_open = tool.execute_python("open('/etc/passwd').read()").await;
        assert!(res_open.is_err(), "direct open() must be blocked");

        let res_sub = tool
            .execute_python("import subprocess\nsubprocess.run(['id'])")
            .await;
        assert!(res_sub.is_err(), "import subprocess must be blocked");
    }

    #[tokio::test]
    async fn test_monty_host_callbacks_read_and_list_workspace() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("data.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let tool = make_tool(dir.path());

        let code = r#"
entries = list_dir(".", 1)
text = read_file("data.txt")
lines = [l for l in text.splitlines() if l]
print(f"count={len(lines)}")
"data.txt" in entries and len(lines) == 3
"#;
        let out = tool.execute_python(code).await.unwrap();
        assert!(out.contains("count=3"));
        assert!(out.contains("=> True"));
    }

    #[tokio::test]
    async fn test_monty_syntax_error_reported_cleanly() {
        let dir = TempDir::new().unwrap();
        let tool = make_tool(dir.path());

        let err = tool
            .execute_python("def broken(:\n    pass")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Python syntax/compile error"));
    }
}
