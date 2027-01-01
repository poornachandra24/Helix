//! Undo for file changes.
//!
//! Before the first mutating tool call of a turn, and again when the turn ends, the workspace is
//! recorded as a git *tree object* using a temporary index. The user's index, branches and
//! history are never touched. `/undo` restores the files a turn changed, skipping any that were
//! modified since. Files ignored by git are not covered. Changes the user made during the turn
//! cannot be told apart from those of commands the agent ran, so they are undone as well; the
//! undone versions stay in the git tree named in the report.

use crate::tools::worktree::git_command;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

struct Turn {
    before: String,
    after: String,
    label: String,
}

/// Snapshots for the turns of one session, newest last.
pub struct Checkpoints {
    repo_root: PathBuf,
    pending: Option<(String, String)>,
    turns: Vec<Turn>,
}

#[derive(Debug, Default)]
pub struct UndoReport {
    pub label: String,
    pub restored: Vec<String>,
    /// Changed again after the turn, or a repository of its own, so left alone.
    pub skipped: Vec<String>,
    /// Git tree with the files as they were before the undo.
    pub undone: String,
}

impl Checkpoints {
    /// `None` when `workspace` is not inside a git repository.
    pub fn new(workspace: &Path) -> Option<Self> {
        let out = git_command(workspace)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        Some(Self {
            repo_root: PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()),
            pending: None,
            turns: Vec::new(),
        })
    }

    fn git(&self, index: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut child = git_command(&self.repo_root)
            // Record and restore the exact bytes.
            .args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"])
            .args(args)
            .env("GIT_INDEX_FILE", index)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Failed to run git")?;
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(input)?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.first().unwrap_or(&""),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    }

    fn temp_index(&self) -> Result<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let index = dir.path().join("index");
        Ok((dir, index))
    }

    fn snapshot(&self) -> Result<String> {
        let (_dir, index) = self.temp_index()?;
        // Starting from the real index lets git skip files it already knows are unchanged.
        let real = git_command(&self.repo_root)
            .args(["rev-parse", "--git-path", "index"])
            .output()?;
        let real = self
            .repo_root
            .join(String::from_utf8_lossy(&real.stdout).trim());
        // With converted line endings the index does not describe the exact bytes.
        if real.is_file() && !crate::tools::worktree::converts_line_endings(&self.repo_root) {
            std::fs::copy(real, &index)?;
        }
        self.git(&index, &["add", "-A"], None)?;
        let tree = self.git(&index, &["write-tree"], None)?;
        Ok(String::from_utf8_lossy(&tree).trim().to_string())
    }

    fn changed(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let (_dir, index) = self.temp_index()?;
        let args = [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            from,
            to,
        ];
        Ok(self
            .git(&index, &args, None)?
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect())
    }

    /// Record the state before a turn's first change. Later calls in the same turn do nothing.
    pub fn begin(&mut self, label: &str) -> Result<()> {
        if self.pending.is_none() {
            self.pending = Some((self.snapshot()?, label.to_string()));
        }
        Ok(())
    }

    /// Record the state after the turn. Returns the files it changed.
    pub fn finish(&mut self) -> Result<Vec<String>> {
        let Some((before, label)) = self.pending.take() else {
            return Ok(Vec::new());
        };
        let after = self.snapshot()?;
        let changed = self.changed(&before, &after)?;
        if !changed.is_empty() {
            self.turns.push(Turn {
                before,
                after,
                label,
            });
        }
        Ok(changed)
    }

    /// Restore the files changed by the most recent turn. `None` if there is nothing to undo.
    pub fn undo(&mut self) -> Result<Option<UndoReport>> {
        let Some(turn) = self.turns.last() else {
            return Ok(None);
        };
        let now = self.snapshot()?;
        let touched_since: HashSet<String> = self.changed(&turn.after, &now)?.into_iter().collect();
        let mut report = UndoReport {
            label: turn.label.clone(),
            undone: turn.after.clone(),
            ..Default::default()
        };

        let (_dir, index) = self.temp_index()?;
        self.git(&index, &["read-tree", &turn.before], None)?;
        let existed: HashSet<String> = self
            .git(&index, &["ls-files", "-z"], None)?
            .split(|b| *b == 0)
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        let mut restore = Vec::new();
        for path in self.changed(&turn.before, &turn.after)? {
            let target = self.repo_root.join(&path);
            // A repository inside this one is a single entry without its files.
            if touched_since.contains(&path) || target.join(".git").exists() {
                report.skipped.push(path);
                continue;
            }
            if existed.contains(&path) {
                restore.extend_from_slice(path.as_bytes());
                restore.push(0);
            } else if let Err(e) = std::fs::remove_file(&target) {
                // The other files can still be restored.
                tracing::warn!("Could not remove '{path}': {e}");
                report.skipped.push(path);
                continue;
            }
            report.restored.push(path);
        }
        let args = ["checkout-index", "-f", "-z", "--stdin"];
        self.git(&index, &args, Some(&restore))?;
        self.turns.pop();
        Ok(Some(report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_restores_only_what_the_turn_changed() {
        let (_dir, root) = crate::tools::worktree_test_repo();
        let root = root.as_path();
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        write("edited.txt", "uncommitted work\n");
        write("deleted.txt", "keep me\n");
        write("later.txt", "v1\n");

        let mut checkpoints = Checkpoints::new(root).unwrap();
        checkpoints.begin("turn one").unwrap();
        write("edited.txt", "agent\n");
        std::fs::remove_file(root.join("deleted.txt")).unwrap();
        write("created.txt", "agent\n");
        write("later.txt", "agent\n");
        assert_eq!(checkpoints.finish().unwrap().len(), 4);
        write("later.txt", "user edited afterwards\n");

        let report = checkpoints.undo().unwrap().unwrap();
        assert_eq!(report.skipped, ["later.txt"]);
        assert_eq!(read("edited.txt"), "uncommitted work\n");
        assert_eq!(read("deleted.txt"), "keep me\n");
        assert_eq!(read("later.txt"), "user edited afterwards\n");
        assert!(!root.join("created.txt").exists());
        assert!(checkpoints.undo().unwrap().is_none());

        let staged = git_command(root)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert!(staged.stdout.is_empty(), "the user's index was touched");
    }

    #[test]
    fn a_cloned_repository_does_not_stop_the_undo() {
        let (_dir, root) = crate::tools::worktree_test_repo();
        let git = |args: &[&str]| git_command(&root).args(args).output().unwrap();
        std::fs::write(root.join("z.txt"), "before\n").unwrap();
        let mut checkpoints = Checkpoints::new(&root).unwrap();
        checkpoints.begin("clone").unwrap();
        git(&["clone", "-q", ".", "vendor/lib"]);
        std::fs::write(root.join("z.txt"), "agent\n").unwrap();
        checkpoints.finish().unwrap();

        let report = checkpoints.undo().unwrap().unwrap();
        assert_eq!(report.restored, ["z.txt"]);
        assert_eq!(report.skipped, ["vendor/lib"]);
        let now = std::fs::read_to_string(root.join("z.txt")).unwrap();
        assert_eq!(now, "before\n");
        let undone = git(&["show", &format!("{}:z.txt", report.undone)]);
        assert_eq!(String::from_utf8_lossy(&undone.stdout), "agent\n");
        assert!(checkpoints.undo().unwrap().is_none());
    }

    #[test]
    fn unavailable_outside_git() {
        assert!(Checkpoints::new(tempfile::tempdir().unwrap().path()).is_none());
    }
}
