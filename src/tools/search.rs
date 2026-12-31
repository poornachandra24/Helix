//! Code search tools: `grep` (file contents) and `glob` (file names).
//!
//! Both are read-only, stay inside the workspace, and honour `.gitignore`.

use crate::tools::Tool;
use crate::tools::policy;
use crate::tools::sandbox::SharedSandbox;
use anyhow::{Context, Result};
use async_trait::async_trait;
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 300;
const DEFAULT_GREP_RESULTS: usize = 100;
const MAX_GLOB_RESULTS: usize = 200;

fn matcher(pattern: &str) -> Result<GlobMatcher> {
    // `*.rs` should match at any depth, like ripgrep's `-g`.
    let pattern = if pattern.contains('/') {
        pattern.trim_start_matches("./").to_string()
    } else {
        format!("**/{pattern}")
    };
    Ok(Glob::new(&pattern)
        .with_context(|| format!("Invalid glob '{pattern}'"))?
        .compile_matcher())
}

/// Every non-ignored file under `start`, with its path relative to `root`, in stable order.
fn files(root: &Path, start: &Path) -> impl Iterator<Item = (PathBuf, PathBuf)> {
    let root = root.to_path_buf();
    WalkBuilder::new(start)
        .hidden(false)
        .require_git(false)
        .filter_entry(|e| e.file_name() != ".git")
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(move |e| {
            let path = e.into_path();
            let relative = path.strip_prefix(&root).unwrap_or(&path).to_path_buf();
            (path, relative)
        })
}

pub struct GrepTool {
    sandbox: SharedSandbox,
}

impl GrepTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents with a regular expression. Returns path:line:text, skipping ignored and binary files. Prefer this over running grep through 'bash'."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression to search for" },
                "path": { "type": "string", "description": "File or directory to search (default: '.')" },
                "glob": { "type": "string", "description": "Only search files matching this glob, e.g. '*.rs'" },
                "ignore_case": { "type": "boolean", "description": "Case-insensitive search (default: false)" },
                "max_results": { "type": "integer", "description": "Maximum matching lines (default: 100)" }
            },
            "required": ["pattern"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let pattern = args["pattern"].as_str().context("'pattern' is required")?;
        let regex = regex::RegexBuilder::new(pattern)
            .case_insensitive(args["ignore_case"].as_bool().unwrap_or(false))
            .build()
            .context("Invalid regular expression")?;
        let filter = args["glob"].as_str().map(matcher).transpose()?;
        let limit = args["max_results"]
            .as_u64()
            .map_or(DEFAULT_GREP_RESULTS, |n| n.clamp(1, 1000) as usize);
        let (root, start) = self
            .sandbox
            .resolve(args["path"].as_str().unwrap_or("."))
            .await?;
        if !start.exists() {
            anyhow::bail!("Path '{}' does not exist", args["path"]);
        }

        let (hits, more) = tokio::task::spawn_blocking(move || {
            let mut hits = Vec::new();
            for (path, relative) in files(&root, &start) {
                if filter.as_ref().is_some_and(|f| !f.is_match(&relative))
                    || policy::is_denied("read_file", &relative.to_string_lossy()).is_some()
                    || path.metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES)
                {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue;
                }
                for (i, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
                    if regex.is_match(line) {
                        if hits.len() == limit {
                            return (hits, true);
                        }
                        let shown: String = line.chars().take(MAX_LINE_CHARS).collect();
                        hits.push(format!("{}:{}:{shown}", relative.display(), i + 1));
                    }
                }
            }
            (hits, false)
        })
        .await?;

        if hits.is_empty() {
            return Ok(format!("No matches for /{pattern}/."));
        }
        let mut out = hits.join("\n");
        if more {
            out.push_str(&format!(
                "\n[stopped at {limit} matches; narrow the pattern, path or glob]"
            ));
        }
        Ok(super::output::fit(out, "MATCHES"))
    }
}

pub struct GlobTool {
    sandbox: SharedSandbox,
}

impl GlobTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }
    fn description(&self) -> &str {
        "Find files by name pattern, e.g. '*.rs' or 'src/**/mod.rs'. Skips ignored files."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern relative to the workspace" },
                "path": { "type": "string", "description": "Directory to search (default: '.')" }
            },
            "required": ["pattern"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let pattern = args["pattern"].as_str().context("'pattern' is required")?;
        let filter = matcher(pattern)?;
        let (root, start) = self
            .sandbox
            .resolve(args["path"].as_str().unwrap_or("."))
            .await?;
        let found: Vec<String> = tokio::task::spawn_blocking(move || {
            files(&root, &start)
                .filter(|(_, relative)| filter.is_match(relative))
                .map(|(_, relative)| relative.display().to_string())
                .take(MAX_GLOB_RESULTS + 1)
                .collect()
        })
        .await?;

        if found.is_empty() {
            return Ok(format!("No files match '{pattern}'."));
        }
        let mut out = found[..found.len().min(MAX_GLOB_RESULTS)].join("\n");
        if found.len() > MAX_GLOB_RESULTS {
            out.push_str("\n[more files match; narrow the pattern]");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::SandboxMode;

    fn workspace() -> (tempfile::TempDir, SharedSandbox) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("build")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn one() {}\nfn two() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.txt"), "fn three\n").unwrap();
        std::fs::write(dir.path().join("build/gen.rs"), "fn ignored() {}\n").unwrap();
        let sandbox = SharedSandbox::new_with_dir(SandboxMode::Local, dir.path().to_path_buf());
        (dir, sandbox)
    }

    #[tokio::test]
    async fn grep_respects_gitignore_glob_and_limit() {
        let (_dir, sandbox) = workspace();
        let tool = GrepTool::new(sandbox);
        let all = tool.call(json!({"pattern": r"fn \w+"})).await.unwrap();
        assert!(all.contains("a.rs:2:fn two() {}") && all.contains("b.txt:1:"));
        assert!(!all.contains("ignored"));

        let rs = json!({"pattern": "FN", "ignore_case": true, "glob": "*.rs", "max_results": 1});
        let rs = tool.call(rs).await.unwrap();
        assert!(rs.contains("a.rs:1:") && !rs.contains("a.rs:2:") && rs.contains("stopped at 1"));

        assert!(tool.call(json!({"pattern": "("})).await.is_err());
        assert!(
            tool.call(json!({"pattern": "x", "path": "../.."}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn glob_finds_files_by_name() {
        let (_dir, sandbox) = workspace();
        let tool = GlobTool::new(sandbox);
        let out = tool.call(json!({"pattern": "*.rs"})).await.unwrap();
        assert!(out.contains("a.rs") && !out.contains("gen.rs"));
        let none = tool.call(json!({"pattern": "*.zig"})).await.unwrap();
        assert!(none.contains("No files match"));
    }
}
