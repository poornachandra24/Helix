//! Presentation of tool output to the model.
//!
//! Long output keeps its head *and* tail, because compilers and test runners put the part that
//! matters last. The full text is saved to a private file that `read_file` may open.

use std::path::{Path, PathBuf};

pub const OUTPUT_MAX_BYTES: usize = 8_000;
const RETENTION: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Truncate at a character boundary, for previews.
pub fn preview(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        text.to_string()
    } else {
        format!("{}...", &text[..text.floor_char_boundary(max_bytes)])
    }
}

/// Directory holding full copies of truncated output.
pub fn output_dir() -> Option<PathBuf> {
    #[cfg(test)]
    let base = Some(std::env::temp_dir().join("helix_test_state"));
    #[cfg(not(test))]
    let base = crate::config::get_state_dir().ok();
    base.map(|d| d.join("tool-output"))
}

/// Resolve `path` if it names a saved output file.
pub fn saved_output_path(path: &str) -> Option<PathBuf> {
    let dir = output_dir()?.canonicalize().ok()?;
    let file = Path::new(path).canonicalize().ok()?;
    (file.starts_with(&dir) && file.is_file()).then_some(file)
}

fn save_full_output(text: &str) -> Option<PathBuf> {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = output_dir()?;
    crate::config::create_private_dir(&dir).ok()?;
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n == 0 {
        remove_expired(&dir);
    }
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let file = dir.join(format!("{stamp}_{}_{n}.log", std::process::id()));
    crate::config::write_private(&file, text.as_bytes()).ok()?;
    Some(file)
}

fn remove_expired(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > RETENTION));
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Fit `text` into the per-result budget, keeping whole lines from both ends where possible.
pub fn fit(text: String, label: &str) -> String {
    fit_within(text, label, OUTPUT_MAX_BYTES)
}

/// Like [`fit`] with a budget of `max_bytes`.
pub fn fit_within(text: String, label: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut head_end = text.floor_char_boundary(max_bytes * 5 / 16);
    if let Some(newline) = text[..head_end].rfind('\n') {
        head_end = newline + 1;
    }
    let mut tail_start = text.ceil_char_boundary(text.len() - max_bytes * 11 / 16);
    if let Some(newline) = text[tail_start..].find('\n')
        && tail_start + newline + 1 < text.len()
    {
        tail_start += newline + 1;
    }
    let omitted = tail_start - head_end;
    let hint = match save_full_output(&text) {
        Some(path) => format!(
            "Full output: read_file(\"{}\", start_line, end_line)",
            path.display()
        ),
        None => "Re-run with a narrower command to see it".to_string(),
    };
    format!(
        "{}\n... [{label} TRUNCATED: {omitted} bytes omitted from the middle. {hint}] ...\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

/// A compact line diff: the changed region with a little context. Not a minimal diff, but it
/// always shows every line that is removed or added (up to `max_lines`).
pub fn diff(old: &str, new: &str, max_lines: usize) -> String {
    const CONTEXT: usize = 2;
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mut out = vec![format!("@@ line {} @@", prefix + 1)];
    out.extend(
        a[prefix.saturating_sub(CONTEXT)..prefix]
            .iter()
            .map(|l| format!("  {l}")),
    );
    out.extend(a[prefix..a.len() - suffix].iter().map(|l| format!("- {l}")));
    out.extend(b[prefix..b.len() - suffix].iter().map(|l| format!("+ {l}")));
    let after = a.len() - suffix;
    out.extend(
        a[after..(after + CONTEXT).min(a.len())]
            .iter()
            .map(|l| format!("  {l}")),
    );
    if out.len() > max_lines {
        let hidden = out.len() - max_lines;
        out.truncate(max_lines);
        out.push(format!("... [{hidden} more diff lines not shown]"));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_ends_and_saves_the_rest() {
        let text = format!(
            "FIRST\n{}LAST: 3 tests failed\n",
            "noise line\n".repeat(3000)
        );
        let out = fit(text.clone(), "STDOUT");
        assert!(out.starts_with("FIRST\n"));
        assert!(out.ends_with("LAST: 3 tests failed\n"));
        assert!(out.contains("STDOUT TRUNCATED"));
        assert!(out.len() < OUTPUT_MAX_BYTES + 400);

        let path = out.split("read_file(\"").nth(1).unwrap();
        let path = path.split('"').next().unwrap();
        let saved = saved_output_path(path).expect("saved file must be readable");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), text);
        std::fs::remove_file(saved).unwrap();
    }

    #[test]
    fn is_safe_on_multibyte_boundaries() {
        assert!(fit("─".repeat(5000), "X").contains("X TRUNCATED"));
        let text = format!("{}é{}", "a".repeat(199), "b".repeat(50));
        assert_eq!(preview(&text, 200), format!("{}...", "a".repeat(199)));
    }

    #[test]
    fn only_saved_output_is_exempt_from_the_workspace() {
        assert!(saved_output_path("/etc/passwd").is_none());
        assert!(saved_output_path("Cargo.toml").is_none());
    }

    #[test]
    fn diff_shows_removed_and_added_lines() {
        let d = diff("a\nb\nc\nd\n", "a\nB\nc\nd\n", 50);
        assert!(d.contains("- b") && d.contains("+ B"));
        assert!(!d.contains("- c"));
        assert!(diff("", &"x\n".repeat(100), 10).contains("more diff lines"));
    }
}
