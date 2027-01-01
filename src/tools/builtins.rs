use crate::tools::Tool;
use crate::tools::output::{self, OUTPUT_MAX_BYTES, fit};
use crate::tools::policy::ApprovalRequest;
use crate::tools::sandbox::{DEFAULT_COMMAND_TIMEOUT, SandboxBackend, SandboxMode, SharedSandbox};
use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use console::style;
use serde_json::{Value, json};
use std::time::Duration;

const MAX_COMMAND_TIMEOUT_SECS: u64 = 3_600;
const MAX_DIFF_LINES: usize = 120;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const IMAGE_ATTACHMENT_PREFIX: &str = "__HELIX_IMAGE_ATTACHMENT__:";

/// Detect image MIME type from file extension (case-insensitive).
pub fn detect_image_mime(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Encode raw image bytes into a base64 `data:<mime>;base64,...` URL.
pub fn encode_image_data_url(bytes: &[u8], mime: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{};base64,{}", mime, b64)
}

/// Read an image file from the sandbox and return a structured attachment marker
/// for `Engine` to inject as a multimodal user message.
pub async fn load_image_attachment(sandbox: &SharedSandbox, path: &str) -> Result<String> {
    let mime = detect_image_mime(path).ok_or_else(|| {
        anyhow::anyhow!(
            "Unsupported image format for '{}'. Supported formats: .png, .jpg, .jpeg, .gif, .webp",
            path
        )
    })?;
    let bytes = sandbox.read_bytes(path).await?;
    if bytes.is_empty() {
        anyhow::bail!("Image file '{}' is empty", path);
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        anyhow::bail!(
            "Image file '{}' is too large ({} bytes, max {} bytes)",
            path,
            bytes.len(),
            MAX_IMAGE_BYTES
        );
    }
    let data_url = encode_image_data_url(&bytes, mime);
    let payload = json!({
        "path": path,
        "mime_type": mime,
        "bytes": bytes.len(),
        "data_url": data_url,
    });
    Ok(format!("{}{}", IMAGE_ATTACHMENT_PREFIX, payload))
}

// BashTool
// ──────────────────────────────────────────────

pub struct BashTool {
    sandbox: SharedSandbox,
}

impl BashTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "Run a shell command (POSIX sh) in the workspace: builds, tests, git, and anything without a dedicated tool. Prefer grep, glob, read_file and str_replace for searching, reading and editing. Commands get no stdin."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "cmd": { "type": "string", "description": "The command to execute" },
                "timeout_secs": { "type": "integer", "description": "Kill the command after this many seconds (default: 300, max: 3600)" }
            },
            "required": ["cmd"]
        })
    }
    fn requires_confirmation(&self) -> bool {
        true
    }

    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        let cmd = required_command(args)?;
        Ok(Some(ApprovalRequest {
            summary: "Run this command".to_string(),
            details: Some(cmd.to_string()),
        }))
    }

    fn timeout(&self, args: &Value) -> Duration {
        // The command's own limit fires first and returns its partial output.
        command_timeout(args) + Duration::from_secs(60)
    }

    async fn call(&self, args: Value) -> Result<String> {
        let cmd = required_command(&args)?;
        if self.sandbox.get_mode() == SandboxMode::Docker {
            println!(
                "🐳 {}",
                style("Running command in sandboxed Docker container (rust:latest)...").cyan()
            );
        }

        let limit = command_timeout(&args);
        let result = self.sandbox.execute_with_timeout(cmd, limit).await?;

        let mut text = format!("exit_code={}\n", result.exit_code);
        if result.timed_out {
            text.push_str(&format!(
                "[killed after {}s; output is partial. Pass a larger timeout_secs if it needs longer]\n",
                limit.as_secs()
            ));
        }
        text.push_str(&fit(result.stdout, "STDOUT"));
        if !result.stderr.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("[stderr]\n");
            text.push_str(&fit(result.stderr, "STDERR"));
        }
        Ok(text)
    }
}

fn required_command(args: &Value) -> Result<&str> {
    match args["cmd"].as_str().map(str::trim) {
        Some(cmd) if !cmd.is_empty() => Ok(cmd),
        _ => anyhow::bail!("'cmd' parameter is required and must not be empty"),
    }
}

fn command_timeout(args: &Value) -> Duration {
    args["timeout_secs"]
        .as_u64()
        .map_or(DEFAULT_COMMAND_TIMEOUT, |s| {
            Duration::from_secs(s.clamp(1, MAX_COMMAND_TIMEOUT_SECS))
        })
}

// ──────────────────────────────────────────────
// ReadFileTool
// ──────────────────────────────────────────────

pub struct ReadFileTool {
    sandbox: SharedSandbox,
}

impl ReadFileTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read the contents of a file (or inspect an image file: .png, .jpg, .jpeg, .gif, .webp). Text lines are returned as '<line number><tab><text>'; the number and tab are not part of the file. Long files are returned in pages: use start_line/end_line (1-indexed, inclusive) to continue."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path":       { "type": "string",  "description": "Absolute or relative file path" },
                "start_line": { "type": "integer", "description": "First line to read (default: 1)" },
                "end_line":   { "type": "integer", "description": "Last line to read (default: all)" }
            },
            "required": ["path"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let path = args["path"].as_str().context("'path' is required")?;
        if detect_image_mime(path).is_some() {
            return load_image_attachment(&self.sandbox, path).await;
        }
        let content = match output::saved_output_path(path) {
            Some(saved) => tokio::fs::read_to_string(saved).await?,
            None => self.sandbox.read_file(path).await?,
        };
        let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let end = args["end_line"].as_u64().map(|e| e as usize);
        Ok(number_lines(&content, start, end))
    }
}

/// Render lines `start..=end` with numbers, stopping at the output budget with a hint on how to
/// read on.
fn number_lines(content: &str, start: usize, end: Option<usize>) -> String {
    let total = content.lines().count();
    if total == 0 {
        return "[empty file]".to_string();
    }
    if start > total {
        return format!("[start_line {start} is past the end; the file has {total} lines]");
    }
    let end = end.unwrap_or(total).clamp(start, total);

    let mut out = String::new();
    let mut last = start;
    for (i, line) in content.lines().enumerate().take(end).skip(start - 1) {
        let number = i + 1;
        let row = format!("{number}\t{line}\n");
        if out.len() + row.len() > OUTPUT_MAX_BYTES {
            if out.is_empty() {
                // One enormous line (minified code, data).
                out = output::preview(&row, OUTPUT_MAX_BYTES);
                out.push_str("\n[line cut short; it is too long to show in full]\n");
            }
            break;
        }
        out.push_str(&row);
        last = number;
    }
    if last < total {
        out.push_str(&format!(
            "[lines {start}-{last} of {total}; continue with start_line={}]",
            last + 1
        ));
    }
    out
}

// ──────────────────────────────────────────────
// ReadImageTool
// ──────────────────────────────────────────────

pub struct ReadImageTool {
    sandbox: SharedSandbox,
}

impl ReadImageTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for ReadImageTool {
    fn name(&self) -> &str {
        "read_image"
    }
    fn description(&self) -> &str {
        "Read an image file (.png, .jpg, .jpeg, .gif, .webp) from the workspace for visual inspection."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the image file" }
            },
            "required": ["path"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let path = args["path"].as_str().context("'path' is required")?;
        load_image_attachment(&self.sandbox, path).await
    }
}

// ──────────────────────────────────────────────
// WriteFileTool
// ──────────────────────────────────────────────

pub struct WriteFileTool {
    sandbox: SharedSandbox,
}

impl WriteFileTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Write (or overwrite) a file with the given content. Creates parent directories as needed."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path":    { "type": "string", "description": "File path to write to" },
                "content": { "type": "string", "description": "Text content to write" }
            },
            "required": ["path", "content"]
        })
    }
    fn requires_confirmation(&self) -> bool {
        true
    }

    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        let path = args["path"].as_str().context("'path' is required")?;
        let content = args["content"].as_str().context("'content' is required")?;
        let current = self.sandbox.read_file(path).await.ok();
        let action = if current.is_some() {
            "Overwrite"
        } else {
            "Create"
        };
        Ok(Some(ApprovalRequest {
            summary: format!("{action} '{path}' ({} bytes)", content.len()),
            details: Some(output::diff(
                current.as_deref().unwrap_or(""),
                content,
                MAX_DIFF_LINES,
            )),
        }))
    }

    async fn call(&self, args: Value) -> Result<String> {
        let path = args["path"].as_str().context("'path' is required")?;
        let content = args["content"].as_str().context("'content' is required")?;
        self.sandbox.write_file(path, content).await?;
        Ok(format!("✅ Written {} bytes to '{}'", content.len(), path))
    }
}

// ──────────────────────────────────────────────
// StrReplaceTool (Surgical File Editing)
// ──────────────────────────────────────────────

pub struct StrReplaceTool {
    sandbox: SharedSandbox,
}

impl StrReplaceTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for StrReplaceTool {
    fn name(&self) -> &str {
        "str_replace"
    }
    fn description(&self) -> &str {
        "Surgically replace a unique block of text ('old_str') with 'new_str' in a file. 'old_str' must match exactly once in the file to prevent accidental changes."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path":    { "type": "string", "description": "File path to modify" },
                "old_str": { "type": "string", "description": "The exact unique text block to be replaced (including surrounding context lines if needed for uniqueness)" },
                "new_str": { "type": "string", "description": "The replacement text" }
            },
            "required": ["path", "old_str", "new_str"]
        })
    }
    fn requires_confirmation(&self) -> bool {
        true
    }

    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        let (path, before, after) = self.replacement(args).await?;
        Ok(Some(ApprovalRequest {
            summary: format!("Edit '{path}'"),
            details: Some(output::diff(&before, &after, MAX_DIFF_LINES)),
        }))
    }

    async fn call(&self, args: Value) -> Result<String> {
        let (path, _, after) = self.replacement(&args).await?;
        self.sandbox.write_file(path, &after).await?;
        Ok(format!(
            "✅ Successfully replaced unique text block in '{}'",
            path
        ))
    }
}

impl StrReplaceTool {
    /// Validate the edit and return `(path, contents before, contents after)`.
    async fn replacement<'a>(&self, args: &'a Value) -> Result<(&'a str, String, String)> {
        let path = args["path"].as_str().context("'path' is required")?;
        let old_str = args["old_str"].as_str().context("'old_str' is required")?;
        let new_str = args["new_str"].as_str().context("'new_str' is required")?;
        if old_str.is_empty() {
            anyhow::bail!("'old_str' must not be empty; use write_file to create a file");
        }

        let current_content = self.sandbox.read_file(path).await?;
        let count = current_content.matches(old_str).count();
        if count == 0 {
            anyhow::bail!(
                "Text block 'old_str' not found in '{}'. Ensure exact character, indentation, and newline match.",
                path
            );
        }
        if count > 1 {
            anyhow::bail!(
                "Text block 'old_str' appeared {} times in '{}'. It must appear exactly once. Include more surrounding lines to make it unique.",
                count,
                path
            );
        }

        let after = current_content.replacen(old_str, new_str, 1);
        Ok((path, current_content, after))
    }
}

// ──────────────────────────────────────────────
// ListDirTool
// ──────────────────────────────────────────────

pub struct ListDirTool {
    sandbox: SharedSandbox,
}

impl ListDirTool {
    pub fn new(sandbox: SharedSandbox) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl Tool for ListDirTool {
    fn name(&self) -> &str {
        "list_dir"
    }
    fn description(&self) -> &str {
        "List the contents of a directory, showing names, types (file/dir), and sizes."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path":  { "type": "string",  "description": "Directory path (default: '.')" },
                "depth": { "type": "integer", "description": "Max recursion depth (default: 1)" }
            },
            "required": []
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let path = args["path"].as_str().unwrap_or(".");
        let max_depth = args["depth"].as_u64().unwrap_or(1) as usize;
        let out = self.sandbox.list_dir(path, max_depth).await?;
        Ok(fit(out, "LISTING"))
    }
}

// ──────────────────────────────────────────────
// WasmExecuteTool
// ──────────────────────────────────────────────

pub struct WasmExecuteTool;

#[async_trait]
impl Tool for WasmExecuteTool {
    fn name(&self) -> &str {
        "wasm_execute"
    }
    fn description(&self) -> &str {
        "Execute a WebAssembly (.wasm) file within a secure, highly-sandboxed guest VM. The WASM module must be saved in the workspace first, and have an entrypoint (like 'main' or '_start'). Requires 'wasm_file' parameter."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "wasm_file": { "type": "string", "description": "The path to the compiled .wasm file to run" }
            },
            "required": ["wasm_file"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let wasm_file = args["wasm_file"].as_str().unwrap_or("").trim().to_string();
        if wasm_file.is_empty() {
            anyhow::bail!("'wasm_file' parameter is required");
        }

        let wasm_sandbox = crate::tools::sandbox::WasmSandbox::new();
        let res = wasm_sandbox.execute_command(&wasm_file).await?;
        Ok(format!("stdout:\n{}\nstderr:\n{}", res.stdout, res.stderr))
    }
}

// ──────────────────────────────────────────────
// AddSkillTool
// ──────────────────────────────────────────────

pub struct AddSkillTool {
    skills_dir: std::path::PathBuf,
}

impl AddSkillTool {
    pub fn new(skills_dir: std::path::PathBuf) -> Self {
        Self { skills_dir }
    }
}

#[async_trait]
impl Tool for AddSkillTool {
    fn name(&self) -> &str {
        "add_skill"
    }
    fn description(&self) -> &str {
        "Save a new domain-specific skill (rules, guidelines, checklist, or quick-start guide) to the agent's long-term memory. The skill becomes available in future sessions through 'load_tool_or_skill'. Requires 'name' (valid filename without extension, lowercase letters, numbers, and hyphens only, max 64 chars), 'description' (brief summary of what the skill does and when to use it, max 1024 chars), and 'content' (detailed description or markdown content)."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The name of the skill (lowercase letters, numbers, and hyphens only, no file extension, max 64 chars)" },
                "description": { "type": "string", "description": "Brief description of what this Skill does and when to use it (max 1024 chars)" },
                "content": { "type": "string", "description": "The markdown or text contents detailing how to perform the skill" }
            },
            "required": ["name", "description", "content"]
        })
    }
    fn requires_confirmation(&self) -> bool {
        true
    }

    async fn approval(&self, args: &Value) -> Result<Option<ApprovalRequest>> {
        Ok(Some(ApprovalRequest {
            summary: format!(
                "Save skill '{}' for future sessions: {}",
                args["name"].as_str().unwrap_or(""),
                output::preview(args["description"].as_str().unwrap_or(""), 200)
            ),
            details: args["content"].as_str().map(|c| output::preview(c, 2_000)),
        }))
    }

    async fn call(&self, args: Value) -> Result<String> {
        let name = args["name"]
            .as_str()
            .context("'name' is required")?
            .trim()
            .to_string();
        let description = args["description"]
            .as_str()
            .context("'description' is required")?
            .trim()
            .to_string();
        let content = args["content"]
            .as_str()
            .context("'content' is required")?
            .trim()
            .to_string();

        if name.is_empty() || content.is_empty() || description.is_empty() {
            anyhow::bail!(
                "All parameters ('name', 'description', and 'content') must be non-empty"
            );
        }

        // Validate name according to Anthropic format: 1-64 chars, lowercase, numbers, and hyphens only
        if name.len() > 64
            || name
                .chars()
                .any(|c| !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '-')
        {
            anyhow::bail!(
                "Skill name must be 1-64 characters and contain only lowercase letters, numbers, and hyphens"
            );
        }

        // Cannot contain reserved words: "anthropic", "claude"
        let name_lower = name.to_lowercase();
        if name_lower.contains("anthropic") || name_lower.contains("claude") {
            anyhow::bail!("Skill name cannot contain reserved words: 'anthropic' or 'claude'");
        }

        // Validate description according to Anthropic format: 1-1024 chars, no XML tags
        if description.len() > 1024 || description.contains('<') || description.contains('>') {
            anyhow::bail!(
                "Skill description must be 1-1024 characters and cannot contain XML tags"
            );
        }

        // Store metadata in Anthropic format (YAML frontmatter at the top of the file)
        let timestamp = chrono::Local::now().to_rfc3339();
        let formatted_content = format!(
            "---\nname: {}\ndescription: {}\ncreated_at: {}\n---\n\n{}",
            name, description, timestamp, content
        );

        let skill_file_name = format!("{}.md", name);
        let path = self.skills_dir.join(skill_file_name);

        tokio::fs::create_dir_all(&self.skills_dir).await?;
        tokio::fs::write(&path, formatted_content).await?;

        Ok(format!(
            "✅ Skill '{}' successfully saved! It will be active in all future sessions.",
            name
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::{SandboxMode, SharedSandbox};

    #[tokio::test]
    async fn test_read_file_tool_range_handling() {
        let current_dir = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new().tempdir_in(&current_dir).unwrap();
        let file_path = dir.path().join("test.txt");
        let path_str = file_path.to_str().unwrap();

        let file_content = (1..=10)
            .map(|i| format!("Line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(&file_path, file_content).await.unwrap();

        let sandbox = SharedSandbox::new(SandboxMode::Local);
        let tool = ReadFileTool::new(sandbox);

        let res = tool
            .call(json!({
                "path": path_str,
                "start_line": 2,
                "end_line": 5
            }))
            .await
            .unwrap();
        assert_eq!(
            res,
            "2\tLine 2\n3\tLine 3\n4\tLine 4\n5\tLine 5\n[lines 2-5 of 10; continue with start_line=6]"
        );

        let res = tool
            .call(json!({
                "path": path_str,
                "start_line": 50,
                "end_line": 60
            }))
            .await
            .unwrap();
        assert!(res.contains("the file has 10 lines"));

        let res = tool.call(json!({ "path": path_str })).await.unwrap();
        assert!(res.starts_with("1\tLine 1\n") && res.ends_with("10\tLine 10\n"));
    }

    #[test]
    fn test_long_files_are_paged() {
        let content = "some source line\n".repeat(2_000);
        let page = number_lines(&content, 1, None);
        assert!(page.len() <= OUTPUT_MAX_BYTES + 100);
        let next: usize = page
            .rsplit("start_line=")
            .next()
            .and_then(|s| s.trim_end_matches(']').parse().ok())
            .expect("hint names the next line");
        assert!(number_lines(&content, next, None).starts_with(&format!("{next}\t")));
        assert!(number_lines(&"é".repeat(9_000), 1, None).contains("line cut short"));
        assert_eq!(number_lines("", 1, None), "[empty file]");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_bash_reports_exit_code_stderr_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = SharedSandbox::new_with_dir(SandboxMode::Local, dir.path().to_path_buf());
        let tool = BashTool::new(sandbox);
        let out = tool
            .call(json!({"cmd": "echo out; echo err >&2; exit 3"}))
            .await
            .unwrap();
        assert_eq!(out, "exit_code=3\nout\n[stderr]\nerr\n");
        let out = tool
            .call(json!({"cmd": "echo partial; sleep 20", "timeout_secs": 1}))
            .await
            .unwrap();
        assert!(out.contains("killed after 1s") && out.contains("partial"));
    }

    #[tokio::test]
    async fn test_write_approval_shows_full_effect_and_survives_multibyte() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = SharedSandbox::new_with_dir(SandboxMode::Local, dir.path().to_path_buf());
        let content = format!("{}é{}", "a".repeat(199), "b".repeat(50));
        let write = WriteFileTool::new(sandbox.clone());
        let args = json!({"path": "f.txt", "content": content});
        assert!(write.approval(&args).await.unwrap().is_some());
        write.call(args).await.unwrap();

        let edit = StrReplaceTool::new(sandbox);
        let args = json!({"path": "f.txt", "old_str": "é", "new_str": "NEW"});
        let shown = edit.approval(&args).await.unwrap().unwrap();
        assert!(shown.details.unwrap().contains("NEW"));
    }

    #[tokio::test]
    async fn test_str_replace_tool() {
        crate::cli::helpers::set_auto_approve(true);
        let current_dir = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new().tempdir_in(&current_dir).unwrap();
        let file_path = dir.path().join("replace_test.txt");
        tokio::fs::write(&file_path, "fn hello() {\n    println!(\"old\");\n}\n")
            .await
            .unwrap();

        let sandbox = SharedSandbox::new(SandboxMode::Local);
        let tool = StrReplaceTool::new(sandbox);

        let res = tool
            .call(json!({
                "path": file_path.to_str().unwrap(),
                "old_str": "    println!(\"old\");",
                "new_str": "    println!(\"new\");"
            }))
            .await
            .unwrap();

        assert!(res.contains("Successfully replaced"));
        let modified = tokio::fs::read_to_string(&file_path).await.unwrap();
        assert_eq!(modified, "fn hello() {\n    println!(\"new\");\n}\n");
    }

    #[tokio::test]
    async fn test_read_file_and_read_image_tools() {
        assert_eq!(detect_image_mime("diagram.PNG"), Some("image/png"));
        assert_eq!(detect_image_mime("photo.jpg"), Some("image/jpeg"));
        assert_eq!(detect_image_mime("anim.webp"), Some("image/webp"));
        assert_eq!(detect_image_mime("notes.txt"), None);

        let current_dir = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new().tempdir_in(&current_dir).unwrap();
        let img_path = dir.path().join("pixel.png");
        // Minimal 1x1 PNG header bytes
        let png_bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        tokio::fs::write(&img_path, png_bytes).await.unwrap();

        let sandbox = SharedSandbox::new(SandboxMode::Local);
        let read_file = ReadFileTool::new(sandbox.clone());
        let read_image = ReadImageTool::new(sandbox);

        let rf_out = read_file
            .call(json!({ "path": img_path.to_str().unwrap() }))
            .await
            .unwrap();
        assert!(rf_out.starts_with(IMAGE_ATTACHMENT_PREFIX));
        assert!(rf_out.contains("data:image/png;base64,"));

        let ri_out = read_image
            .call(json!({ "path": img_path.to_str().unwrap() }))
            .await
            .unwrap();
        assert_eq!(rf_out, ri_out);
    }
}
