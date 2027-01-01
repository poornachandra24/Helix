use anyhow::Result;
use chrono::{DateTime, Local};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

// ──────────────────────────────────────────────
// Session
// ──────────────────────────────────────────────

pub struct Session {
    pub id: String,
    pub path: PathBuf,
}

impl Session {
    pub fn new(session_id: Option<&str>) -> Result<Self> {
        let state_dir = crate::config::get_state_dir()?.join("sessions");
        crate::config::create_private_dir(&state_dir)?;

        let id = session_id.map(|s| s.to_string()).unwrap_or_else(|| {
            // The process id keeps sessions started in the same second apart.
            let time = Local::now().format("%Y%m%d_%H%M%S");
            format!("{time}_{}", std::process::id())
        });

        let path = state_dir.join(format!("{}.jsonl", id));
        Ok(Self { id, path })
    }

    /// Log of a subagent, kept apart from the sessions a user can resume.
    pub fn for_agent(name: &str) -> Result<Self> {
        let dir = crate::config::get_state_dir()?.join("sessions/agents");
        crate::config::create_private_dir(&dir)?;
        let time = Local::now().format("%Y%m%d_%H%M%S_%3f");
        let id = format!("{time}_{}_{name}", std::process::id());
        let path = dir.join(format!("{id}.jsonl"));
        Ok(Self { id, path })
    }

    /// Append an event to the session log, stamping it with the current time.
    pub fn append(&self, mut event: Value) -> Result<()> {
        event["ts"] = serde_json::json!(Local::now().to_rfc3339());
        if event["event"] == "user_input"
            && let Ok(dir) = std::env::current_dir()
        {
            event["dir"] = serde_json::json!(dir);
        }
        redact_value(&mut event);
        let line = serde_json::to_string(&event)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        crate::config::restrict(&self.path, 0o600);
        writeln!(file, "{}", line)?;
        Ok(())
    }

    /// Reconstruct a conversation message history from a session file.
    /// Tool calls and results are restored too. Logs written before 0.7 only contain tool names,
    /// so for those the conversation text alone is restored.
    pub fn load_messages(path: &Path) -> Result<Vec<Value>> {
        let file = fs::File::open(path)?;
        let reader = BufReader::new(file);
        let mut messages = Vec::new();

        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };

            match event["event"].as_str() {
                Some("user_input") => {
                    if let Some(content) = event["content"].as_str() {
                        messages.push(serde_json::json!({
                            "role": "user", "content": content, "_input": content
                        }));
                    }
                }
                // Sent by the user during a turn.
                Some("user_note") => {
                    if let Some(content) = event["content"].as_str() {
                        messages.push(serde_json::json!({
                            "role": "user", "content": content, "_note": true
                        }));
                    }
                }
                Some("end_turn") => {
                    if let Some(content) = event["content"].as_str() {
                        messages
                            .push(serde_json::json!({ "role": "assistant", "content": content }));
                    }
                }
                Some("tool_calls") if event["message"].is_object() => {
                    messages.push(event["message"].clone());
                }
                Some("tool_result") => {
                    if let Some(id) = event["tool_call_id"].as_str() {
                        messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "content": event["result"].as_str().unwrap_or("")
                        }));
                    }
                }
                _ => {}
            }
        }

        super::context::close_dangling_calls(&mut messages);
        Ok(messages)
    }

    /// Remove the last turn (from the last user_input onwards) from the session file.
    pub fn forget_last_turn(&self) -> Result<bool> {
        if !self.path.exists() {
            return Ok(false);
        }
        let content = fs::read_to_string(&self.path)?;
        let lines: Vec<&str> = content.lines().collect();
        let mut last_user_idx = None;
        for (i, line) in lines.iter().enumerate() {
            if let Ok(event) = serde_json::from_str::<Value>(line)
                && event["event"] == "user_input"
            {
                last_user_idx = Some(i);
            }
        }

        if let Some(idx) = last_user_idx {
            let kept_lines = &lines[..idx];
            let mut new_content = kept_lines.join("\n");
            if !kept_lines.is_empty() {
                new_content.push('\n');
            }
            crate::config::write_private(&self.path, new_content.as_bytes())?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

// ──────────────────────────────────────────────
// Session listing
// ──────────────────────────────────────────────

#[derive(Debug)]
pub struct SessionMeta {
    pub id: String,
    pub path: PathBuf,
    pub modified_at: DateTime<Local>,
}

impl SessionMeta {
    /// Reads the whole log, so call this only for sessions that are shown.
    pub fn event_count(&self) -> usize {
        fs::read_to_string(&self.path).map_or(0, |log| log.lines().count())
    }
}

/// List all saved sessions, sorted by most-recently-modified first.
pub fn list_sessions() -> Result<Vec<SessionMeta>> {
    let state_dir = crate::config::get_state_dir()?.join("sessions");
    if !state_dir.exists() {
        return Ok(vec![]);
    }

    let mut sessions: Vec<SessionMeta> = fs::read_dir(&state_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter_map(|entry| {
            let path = entry.path();
            let id = path.file_stem()?.to_string_lossy().to_string();
            let meta = entry.metadata().ok()?;
            let modified: DateTime<Local> = meta.modified().ok()?.into();

            Some(SessionMeta {
                id,
                path,
                modified_at: modified,
            })
        })
        .collect();

    sessions.sort_by_key(|b| std::cmp::Reverse(b.modified_at));
    Ok(sessions)
}

/// The most recent session whose last request was made in `dir`.
pub fn last_session_in(dir: &Path) -> Result<Option<SessionMeta>> {
    let last_dir = |meta: &SessionMeta| {
        let log = fs::read_to_string(&meta.path).ok()?;
        let event = log
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["event"] == "user_input")?;
        event["dir"].as_str().map(PathBuf::from)
    };
    Ok(list_sessions()?
        .into_iter()
        .find(|meta| last_dir(meta).as_deref() == Some(dir)))
}

fn redact_value(value: &mut Value) {
    match value {
        Value::String(s) => {
            *s = redact_secrets(s);
        }
        Value::Array(arr) => {
            for v in arr {
                redact_value(v);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower_k = k.to_lowercase();
                let is_secret = lower_k.contains("api_key")
                    || lower_k.contains("secret")
                    || lower_k.contains("password");
                if is_secret
                    && let Value::String(s) = v
                    && !s.is_empty()
                {
                    *s = "[REDACTED_CREDENTIALS]".to_string();
                    continue;
                }
                // The arguments of a tool call are JSON inside a string.
                if k == "arguments"
                    && let Value::String(s) = v
                {
                    *s = redact_text(s);
                    continue;
                }
                redact_value(v);
            }
        }
        _ => {}
    }
}

/// Replace credentials in a well-known format. These consist of letters, digits, `-` and `_` only,
/// so unlike [`redact_secrets`] this cannot hide a part of a command from someone who approves it.
pub fn redact_known_tokens(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;

    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)
            \b(?:
                sk-[A-Za-z0-9_-]{17,}
              | AIzaSy[A-Za-z0-9_-]{14,}
              | gh[pousr]_[A-Za-z0-9]{20,} | github_pat_[A-Za-z0-9_]{20,}
              | glpat-[A-Za-z0-9_-]{16,}
              | xox[abeoprs]-[A-Za-z0-9-]{10,}
              | (?:AKIA|ASIA)[A-Z0-9]{16}
              | hf_[A-Za-z0-9]{20,} | npm_[A-Za-z0-9]{30,}
              | eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}
            )",
        )
        .expect("valid pattern")
    });
    TOKENS.replace_all(text, "[REDACTED_API_KEY]").into_owned()
}

/// Replace anything that looks like a credential, leaving all other text (including its
/// whitespace) untouched.
pub fn redact_secrets(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;

    static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----")
            .expect("valid pattern")
    });
    // Shell and .env style assignments, e.g. `DB_PASSWORD=hunter22`.
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\b([A-Z0-9_]*(?:API_KEY|SECRET|TOKEN|PASSWORD|ACCESS_KEY)[A-Z0-9_]*=["']?)([^\s"'$]{6,})"#,
        )
        .expect("valid pattern")
    });

    // HTTP headers, e.g. `Authorization: Bearer abc12345`.
    static HEADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)\b((?:authorization|x[a-z-]*-key): *(?:[a-z]+ +)?|bearer +)([^\s"'$<\[{]{8,})"#,
        )
        .expect("valid pattern")
    });
    // Options and parameters, e.g. `--token=abc123` and `?api_key=abc123`. Not every assignment in
    // lower case, as most of those are code.
    static PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)((?:--|[?&])[a-z0-9_-]*(?:api[_-]?key|secret|token|password)=["']?)([^\s"'$&]{6,})"#,
        )
        .expect("valid pattern")
    });

    let text = PRIVATE_KEY.replace_all(text, "[REDACTED_PRIVATE_KEY]");
    let text = redact_known_tokens(&text);
    let text = HEADER.replace_all(&text, "${1}[REDACTED_CREDENTIALS]");
    let text = PARAMETER.replace_all(&text, "${1}[REDACTED_CREDENTIALS]");
    ASSIGNMENT
        .replace_all(&text, "${1}[REDACTED_CREDENTIALS]")
        .into_owned()
}

/// Like [`redact_secrets`], but text that is JSON, such as tool arguments, is also checked for
/// fields whose name says that they hold a credential.
pub fn redact_text(text: &str) -> String {
    if text.starts_with(['{', '['])
        && let Ok(mut value) = serde_json::from_str::<Value>(text)
    {
        let original = value.clone();
        redact_value(&mut value);
        return if value == original {
            text.to_string()
        } else {
            value.to_string()
        };
    }
    redact_secrets(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_redact_secrets() {
        let input = "Here is my key: sk-proj-123456789012345678901234567890 and anthropic key: \"sk-ant-123456789012345678901234567890\"";
        let expected =
            "Here is my key: [REDACTED_API_KEY] and anthropic key: \"[REDACTED_API_KEY]\"";
        assert_eq!(redact_secrets(input), expected);
    }

    #[test]
    fn credentials_in_commands_are_redacted() {
        let hidden = [
            "curl -H 'Authorization: Bearer secret_token_xyz' https://x",
            "curl -H \"xi-api-key: secret_token_xyz\" https://x",
            "Authorization: Basic secret_token_xyz",
            "export DB_PASSWORD=secret_token_xyz; run",
            "MY_API_KEY='secret_token_xyz' run",
            "deploy --token=secret_token_xyz",
            "curl 'https://x/?api_key=secret_token_xyz&q=1'",
        ];
        for text in hidden {
            let shown = redact_secrets(text);
            assert!(!shown.contains("secret_token_xyz"), "{shown}");
        }
        for text in [
            "the bearer of this letter",
            "run --max-tokens=1000000",
            "client(max_tokens=1000000, token=get_token())",
            "key = lookup(x)",
            "let token = tokens.next();",
            "author=someone",
            "Authorization: Bearer $TOKEN",
        ] {
            assert_eq!(redact_secrets(text), text);
        }
    }

    #[test]
    fn test_redact_value_credentials() {
        let mut val = json!({
            "user_input": "connect",
            "api_key": "some_plain_text_api_key",
            "password": "mysecretpassword",
            "nested": {
                "secret_token": "some_value"
            }
        });

        redact_value(&mut val);

        assert_eq!(val["api_key"], "[REDACTED_CREDENTIALS]");
        assert_eq!(val["password"], "[REDACTED_CREDENTIALS]");
        assert_eq!(val["nested"]["secret_token"], "[REDACTED_CREDENTIALS]");
    }

    #[test]
    fn credentials_in_tool_arguments_are_redacted_and_the_json_stays_valid() {
        for cmd in [
            r#"export DB_PASSWORD="hunter2222""#,
            r#"curl -d "X_TOKEN=hunter2222" url"#,
        ] {
            let arguments = json!({"cmd": cmd}).to_string();
            let mut event = json!({"tool_calls": [{"function": {"arguments": arguments}}]});
            redact_value(&mut event);
            let saved = event["tool_calls"][0]["function"]["arguments"].as_str();
            let saved: Value = serde_json::from_str(saved.unwrap()).unwrap();
            assert!(!saved["cmd"].as_str().unwrap().contains("hunter2222"));
        }
        let untouched = r#"{ "cmd":  "ls" }"#;
        assert_eq!(redact_text(untouched), untouched);
    }

    #[test]
    fn test_redaction_keeps_code_intact() {
        let code = "fn f() {\n    let token = next_token();\n\n\tpassword: String,\n}\n";
        assert_eq!(redact_secrets(code), code);
        assert_eq!(
            redact_secrets("export DB_PASSWORD='hunter2222' # note"),
            "export DB_PASSWORD='[REDACTED_CREDENTIALS]' # note"
        );
        for secret in [
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "AKIAIOSFODNN7EXAMPLE",
            "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----",
        ] {
            let out = redact_secrets(&format!("a {secret} b"));
            assert!(!out.contains(secret) && out.starts_with("a [") && out.ends_with("] b"));
        }
    }

    #[test]
    fn test_resume_restores_tool_history() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session {
            id: "t".into(),
            path: dir.path().join("t.jsonl"),
        };
        let call = json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c1"}, {"id": "c2"}]});
        for event in [
            json!({"event": "user_input", "content": "go"}),
            json!({"event": "tool_calls", "tools": ["bash"], "message": call}),
            json!({"event": "tool_result", "tool": "bash", "tool_call_id": "c1", "result": "  indented\n"}),
            json!({"event": "tool_result", "tool": "old_format", "result": "x"}),
            json!({"event": "end_turn", "content": "done"}),
        ] {
            session.append(event).unwrap();
        }
        let messages = Session::load_messages(&session.path).unwrap();
        let roles: Vec<_> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant"]);
        assert_eq!(messages[2]["content"], "  indented\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&session.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
