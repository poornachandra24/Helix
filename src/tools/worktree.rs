//! Isolated git worktrees for `sandbox_mode = "worktree"`.
//!
//! A turn works on a copy of the repository that starts from the user's *current* files,
//! including uncommitted and untracked ones. Afterwards the agent's changes are merged back file
//! by file. A file the user touched in the meantime is never overwritten: the merge stops being
//! automatic for that file and the worktree is kept so nothing is lost.

use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Git sets these for its hooks. They take precedence over the current directory, so a program
/// started from a hook would otherwise work on that repository wherever it runs git.
const REPOSITORY_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// Make `command` find the repository by its current directory.
pub(crate) fn ignore_outer_repository(command: &mut Command) {
    for name in REPOSITORY_VARIABLES {
        command.env_remove(name);
    }
}

/// `git` for the repository that `dir` belongs to.
pub(crate) fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir);
    ignore_outer_repository(&mut command);
    command
}

pub(super) fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>> {
    let output = git_command(dir)
        // Files are copied and compared byte for byte.
        .args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"])
        .args(args)
        .output()
        .context("Failed to run git")?;
    if !output.status.success() {
        let shown: Vec<_> = args.iter().map(|a| a.as_ref().to_string_lossy()).collect();
        bail!(
            "git {} failed: {}",
            shown.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// Whether git changes line endings in this repository, so that files may differ from what was
/// committed without counting as changed.
pub(crate) fn converts_line_endings(dir: &Path) -> bool {
    let setting = git_command(dir)
        .args(["config", "--get", "core.autocrlf"])
        .output();
    setting.is_ok_and(|out| {
        matches!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "true" | "input"
        )
    })
}

fn git_line(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git(dir, args)?).trim().to_string())
}

fn nul_list(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Copy a file or symlink, replacing whatever is at `dest`.
fn copy_entry(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    if src.symlink_metadata()?.is_symlink() {
        let _ = std::fs::remove_file(dest);
        std::os::unix::fs::symlink(std::fs::read_link(src)?, dest)?;
        return Ok(());
    }
    if dest.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        std::fs::remove_file(dest)?;
    }
    std::fs::copy(src, dest).with_context(|| format!("Failed to copy '{}'", src.display()))?;
    Ok(())
}

/// Contents for comparison; a symlink is compared by its target. `None` if absent.
fn fingerprint(path: &Path) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if meta.is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        return Some(target.to_string_lossy().into_owned().into_bytes());
    }
    std::fs::read(path).ok()
}

/// What happened when a turn's changes were merged back.
#[derive(Debug, Default)]
pub struct MergeReport {
    pub applied: Vec<String>,
    pub conflicts: Vec<String>,
    /// Where work that was not applied can be found: `(branch, directory)`.
    pub kept: Option<(String, PathBuf)>,
}

impl MergeReport {
    /// What the user should be told, if anything.
    pub fn message(&self) -> Option<String> {
        let (branch, dir) = self.kept.as_ref()?;
        let dir = dir.display();
        Some(if self.conflicts.is_empty() {
            format!(
                "The turn did not finish, so nothing was applied to your files. The partial work is on branch '{branch}' in {dir}"
            )
        } else {
            format!(
                "Merged {} file(s). You also changed {}, so the agent's version was not applied. It is on branch '{branch}' in {dir}",
                self.applied.len(),
                self.conflicts.join(", "),
            )
        })
    }
}

/// Whether `dir` is in a repository that worktrees can be made from.
pub fn is_supported(dir: &Path) -> bool {
    git(dir, &["rev-parse", "--verify", "HEAD"]).is_ok()
}

#[derive(Debug)]
pub struct Worktree {
    repo_root: PathBuf,
    root: PathBuf,
    /// Workspace directory relative to the repository root.
    prefix: PathBuf,
    branch: String,
    baseline: String,
}

impl Worktree {
    pub fn create(workspace: &Path) -> Result<Self> {
        let repo_root = git_line(workspace, &["rev-parse", "--show-toplevel"]).context(
            "Worktree sandbox mode needs a git repository. Choose another sandbox mode with /config",
        )?;
        let repo_root = PathBuf::from(repo_root);
        git(&repo_root, &["rev-parse", "--verify", "HEAD"]).context(
            "Worktree sandbox mode needs at least one commit. Commit something or choose another sandbox mode",
        )?;
        let prefix = PathBuf::from(git_line(workspace, &["rev-parse", "--show-prefix"])?);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let branch = format!("helix-agent-{nanos:x}");
        let base = match std::env::var_os("HELIX_WORKTREE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => directories::BaseDirs::new()
                .map(|d| d.home_dir().join(".worktrees"))
                .unwrap_or_else(|| std::env::temp_dir().join(".helix_worktrees")),
        };
        let repo_name = repo_root.file_name().unwrap_or(OsStr::new("repo"));
        let root = base.join(repo_name).join(&branch);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        git(
            &repo_root,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new(&branch),
                root.as_os_str(),
                OsStr::new("HEAD"),
            ],
        )?;

        let mut worktree = Self {
            repo_root,
            root,
            prefix,
            branch,
            baseline: String::new(),
        };
        if let Err(e) = worktree.copy_working_state() {
            let _ = worktree.remove();
            return Err(e.context("Failed to copy uncommitted changes into the worktree"));
        }
        Ok(worktree)
    }

    fn copy_working_state(&mut self) -> Result<()> {
        let changed = git(
            &self.repo_root,
            &["diff", "--name-only", "--no-renames", "-z", "HEAD"],
        )?;
        let untracked = git(
            &self.repo_root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        let mut paths = [nul_list(&changed), nul_list(&untracked)].concat();
        if converts_line_endings(&self.repo_root) {
            let tracked = git(&self.repo_root, &["ls-files", "-z"])?;
            paths.extend(nul_list(&tracked).into_iter().filter(|path| {
                fingerprint(&self.repo_root.join(path)) != fingerprint(&self.root.join(path))
            }));
        }
        for path in &paths {
            let src = self.repo_root.join(path);
            let dest = self.root.join(path);
            match src.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {} // submodule or nested repository
                Ok(_) => copy_entry(&src, &dest)?,
                Err(_) => {
                    let _ = std::fs::remove_file(&dest);
                }
            }
        }
        self.commit_all("helix: starting point")?;
        self.baseline = git_line(&self.root, &["rev-parse", "HEAD"])?;

        // Ignored files that builds commonly need. Copied after the baseline and never merged.
        for file in [".env", "mcp_config.json", ".cargo/config.toml"] {
            let src = self.workspace_in(&self.repo_root).join(file);
            let dest = self.path().join(file);
            if src.is_file() && !dest.exists() {
                copy_entry(&src, &dest)?;
            }
        }
        #[cfg(unix)]
        self.link_dependencies()?;
        Ok(())
    }

    /// Make installed dependencies (`node_modules`, virtual environments) available without
    /// copying them. Each becomes a real directory whose entries point to the originals, so
    /// installing or deleting packages in the worktree leaves the user's directory alone.
    #[cfg(unix)]
    fn link_dependencies(&self) -> Result<()> {
        let ignored = git(
            &self.repo_root,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
        )?;
        for path in nul_list(&ignored) {
            let src = self.repo_root.join(&path);
            let dest = self.root.join(&path);
            let usable = match src.file_name().and_then(OsStr::to_str) {
                Some("node_modules") => true,
                // Would import the original code instead of the copy.
                Some(".venv" | "venv") => !has_editable_install(&src, &self.repo_root),
                _ => false,
            };
            if usable && src.is_dir() && dest.symlink_metadata().is_err() {
                link_entries(&src, &dest)?;
            }
        }
        Ok(())
    }

    fn commit_all(&self, message: &str) -> Result<()> {
        git(&self.root, &["add", "-A"])?;
        git(
            &self.root,
            &[
                "-c",
                "user.name=Helix",
                "-c",
                "user.email=helix@localhost",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--quiet",
                "--allow-empty",
                "--no-verify",
                "-m",
                message,
            ],
        )?;
        Ok(())
    }

    fn workspace_in(&self, root: &Path) -> PathBuf {
        if self.prefix.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&self.prefix)
        }
    }

    /// The workspace directory inside the worktree.
    pub fn path(&self) -> PathBuf {
        self.workspace_in(&self.root)
    }

    /// Paths the agent changed since the start, including changes it committed itself.
    fn changed_paths(&self) -> Result<Vec<String>> {
        git(&self.root, &["add", "-A"])?;
        let args = [
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            &self.baseline,
        ];
        Ok(nul_list(&git(&self.root, &args)?))
    }

    /// Apply the agent's changes to the user's files. Where both sides changed a file, the
    /// changes are combined if they do not overlap; otherwise the user's version stays.
    fn merge_back(&self) -> Result<MergeReport> {
        let mut report = MergeReport::default();
        for path in self.changed_paths()? {
            let theirs = self.root.join(&path);
            let ours = self.repo_root.join(&path);
            let current = fingerprint(&ours);
            if current == fingerprint(&theirs) {
                continue;
            }
            let baseline = self.baseline_bytes(&path);
            if current != baseline {
                match baseline.and_then(|base| combine(&ours, &base, &theirs)) {
                    Some(merged) => {
                        std::fs::write(&ours, merged)?;
                        report.applied.push(path);
                    }
                    None => report.conflicts.push(path),
                }
                continue;
            }
            if theirs.symlink_metadata().is_ok() {
                copy_entry(&theirs, &ours)?;
            } else if ours.symlink_metadata().is_ok() {
                std::fs::remove_file(&ours)?;
            }
            report.applied.push(path);
        }
        Ok(report)
    }

    /// The file as it was when the turn began, with checkout filters (line endings) applied.
    fn baseline_bytes(&self, path: &str) -> Option<Vec<u8>> {
        let spec = format!("{}:{path}", self.baseline);
        git(&self.root, &["cat-file", "--filters", &spec])
            .or_else(|_| git(&self.root, &["cat-file", "blob", &spec]))
            .ok()
    }

    /// End the turn: apply the changes, or set them aside if it failed.
    pub fn finish(self, success: bool) -> Result<MergeReport> {
        if success {
            let mut report = self
                .merge_back()
                .with_context(|| format!("Changes are kept in {}", self.root.display()))?;
            if report.conflicts.is_empty() {
                self.remove()?;
            } else {
                self.commit_all("helix: unmerged work")?;
                report.kept = Some((self.branch.clone(), self.root.clone()));
            }
            return Ok(report);
        }
        let mut report = MergeReport::default();
        if self.changed_paths()?.is_empty() {
            self.remove()?;
        } else {
            self.commit_all("helix: unfinished work")?;
            report.kept = Some((self.branch.clone(), self.root.clone()));
        }
        Ok(report)
    }

    fn remove(&self) -> Result<()> {
        git(
            &self.repo_root,
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                self.root.as_os_str(),
            ],
        )?;
        git(&self.repo_root, &["branch", "-D", &self.branch])?;
        Ok(())
    }
}

/// Fill `dest` with links to the entries of `src`.
#[cfg(unix)]
fn link_entries(src: &Path, dest: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let (from, name) = (entry.path(), entry.file_name());
        let to = dest.join(&name);
        let name = name.to_string_lossy();
        if entry.file_type()?.is_symlink() {
            // Packages of the same repository are linked relatively and must mean the copy.
            symlink(std::fs::read_link(&from)?, to)?;
        } else if name.starts_with('@') && from.is_dir() {
            link_entries(&from, &to)?;
        } else if !matches!(&*name, ".cache" | ".vite" | ".vite-temp") {
            symlink(&from, to)?;
        }
    }
    Ok(())
}

/// Whether packages in a virtual environment are loaded from inside `repo`.
#[cfg(unix)]
fn has_editable_install(venv: &Path, repo: &Path) -> bool {
    let repo = repo.to_string_lossy();
    let entries = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries(venv.join("lib"))
        .flat_map(|python| entries(python.path().join("site-packages")))
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.ends_with(".pth") || (name.starts_with("__editable__") && name.ends_with(".py"))
        })
        .any(|entry| std::fs::read_to_string(entry.path()).is_ok_and(|text| text.contains(&*repo)))
}

/// Three-way merge of a text file. `None` if the changes overlap or it is not plain text.
fn combine(ours: &Path, base: &[u8], theirs: &Path) -> Option<Vec<u8>> {
    for path in [ours, theirs] {
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
    }
    let file = tempfile::NamedTempFile::new().ok()?;
    std::fs::write(file.path(), base).ok()?;
    let args = [OsStr::new("merge-file"), OsStr::new("-p"), OsStr::new("-q")];
    let paths = [ours, file.path(), theirs].map(Path::as_os_str);
    git(ours.parent()?, &[&args[..], &paths[..]].concat()).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        // Keep worktrees out of the home directory while testing.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            std::env::set_var(
                "HELIX_WORKTREE_DIR",
                std::env::temp_dir().join("helix_test_worktrees"),
            );
        });
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        for (path, text) in [("a.txt", "a1\n"), ("b.txt", "b1\n"), ("sub/c.txt", "c1\n")] {
            std::fs::write(root.join(path), text).unwrap();
        }
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["add", "-A"],
            &["commit", "-qm", "init"],
        ] {
            git(&root, args).unwrap();
        }
        (dir, root.canonicalize().unwrap())
    }

    fn read(p: PathBuf) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn starts_from_uncommitted_work_and_keeps_it() {
        let (_d, root) = repo();
        std::fs::write(root.join("a.txt"), "a1\nmine\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "u\n").unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();

        let wt = Worktree::create(&root).unwrap();
        assert_eq!(read(wt.path().join("a.txt")), "a1\nmine\n");
        assert_eq!(read(wt.path().join("untracked.txt")), "u\n");
        assert!(!wt.path().join("b.txt").exists());

        std::fs::write(wt.path().join("a.txt"), "a1\nmine\nagent\n").unwrap();
        assert!(wt.finish(true).unwrap().message().is_none());
        assert_eq!(read(root.join("a.txt")), "a1\nmine\nagent\n");
        assert!(!root.join("b.txt").exists());
    }

    #[test]
    #[cfg(unix)]
    fn dependencies_are_available_and_the_originals_stay_untouched() {
        let (_dir, repo) = repo();
        std::fs::write(repo.join(".gitignore"), "node_modules/\n.venv/\n").unwrap();
        let modules = repo.join("app/node_modules");
        for dir in ["left", "@org/right", ".cache"] {
            std::fs::create_dir_all(modules.join(dir)).unwrap();
            std::fs::write(modules.join(dir).join("index.js"), "x").unwrap();
        }
        std::fs::create_dir_all(repo.join("app/local")).unwrap();
        std::fs::write(repo.join("app/local/v.js"), "old").unwrap();
        std::os::unix::fs::symlink("../local", modules.join("local")).unwrap();
        let packages = repo.join(".venv/lib/python3/site-packages");
        std::fs::create_dir_all(&packages).unwrap();
        let editable = packages.join("x.pth");
        std::fs::write(&editable, repo.to_string_lossy().as_bytes()).unwrap();

        let copy = Worktree::create(&repo).unwrap();
        let linked = copy.path().join("app/node_modules");
        assert_eq!(read(linked.join("@org/right/index.js")), "x");
        assert!(!linked.join(".cache").exists());
        // An editable install would run the user's code instead of the agent's.
        assert!(!copy.path().join(".venv").exists());
        std::fs::write(copy.path().join("app/local/v.js"), "new").unwrap();
        assert_eq!(read(linked.join("local/v.js")), "new");
        std::fs::remove_dir_all(&linked).unwrap();

        let report = copy.finish(true).unwrap();
        assert_eq!(report.applied, ["app/local/v.js"]);
        assert_eq!(read(modules.join("left/index.js")), "x");

        std::fs::remove_file(editable).unwrap();
        let copy = Worktree::create(&repo).unwrap();
        assert!(copy.path().join(".venv/lib").exists());
        copy.finish(true).unwrap();
        assert!(packages.exists() && modules.join("left/index.js").exists());
    }

    #[test]
    fn merges_new_directories_deletions_and_agent_commits() {
        let (_d, root) = repo();
        let wt = Worktree::create(&root).unwrap();
        let path = wt.path();
        std::fs::create_dir_all(path.join("new/deep")).unwrap();
        std::fs::write(path.join("new/deep/é f.txt"), "n\n").unwrap();
        std::fs::write(path.join("a.txt"), "committed\n").unwrap();
        wt.commit_all("agent commit").unwrap();
        std::fs::remove_file(path.join("b.txt")).unwrap();

        assert!(wt.finish(true).unwrap().message().is_none());
        assert_eq!(read(root.join("new/deep/é f.txt")), "n\n");
        assert_eq!(read(root.join("a.txt")), "committed\n");
        assert!(!root.join("b.txt").exists());
        assert!(!path.exists(), "worktree is cleaned up");
        let branches = git_line(&root, &["branch", "--list", "helix-agent-*"]).unwrap();
        assert!(branches.is_empty(), "branch is cleaned up: {branches}");
    }

    #[test]
    fn never_overwrites_a_concurrent_user_edit() {
        let (_d, root) = repo();
        let wt = Worktree::create(&root).unwrap();
        let path = wt.path();
        std::fs::write(path.join("a.txt"), "agent\n").unwrap();
        std::fs::write(path.join("b.txt"), "agent\n").unwrap();
        std::fs::write(root.join("a.txt"), "user\n").unwrap();

        let report = wt.finish(true).unwrap();
        assert!(report.message().unwrap().contains("a.txt"));
        assert_eq!(
            (report.applied, report.conflicts.len()),
            (vec!["b.txt".into()], 1)
        );
        assert_eq!(read(root.join("a.txt")), "user\n");
        assert_eq!(read(root.join("b.txt")), "agent\n");
        assert_eq!(read(path.join("a.txt")), "agent\n");
    }

    #[test]
    fn combines_edits_to_different_parts_of_a_file() {
        let (_d, root) = repo();
        std::fs::write(root.join("a.txt"), "1\n2\n3\n4\n5\n6\n7\n").unwrap();
        let first = Worktree::create(&root).unwrap();
        let second = Worktree::create(&root).unwrap();
        std::fs::write(first.path().join("a.txt"), "one\n2\n3\n4\n5\n6\n7\n").unwrap();
        std::fs::write(second.path().join("a.txt"), "1\n2\n3\n4\n5\n6\nseven\n").unwrap();
        assert!(first.finish(true).unwrap().message().is_none());
        assert!(second.finish(true).unwrap().message().is_none());
        assert_eq!(read(root.join("a.txt")), "one\n2\n3\n4\n5\n6\nseven\n");
    }

    #[test]
    fn failed_turn_keeps_partial_work_aside() {
        let (_d, root) = repo();
        let wt = Worktree::create(&root).unwrap();
        let path = wt.path();
        std::fs::write(path.join("a.txt"), "partial\n").unwrap();
        let message = wt.finish(false).unwrap().message();
        assert!(message.unwrap().contains("partial work"));
        assert_eq!(read(root.join("a.txt")), "a1\n");
        assert_eq!(read(path.join("a.txt")), "partial\n");
    }

    #[test]
    fn works_from_a_subdirectory_and_refuses_non_repositories() {
        let (_d, root) = repo();
        let wt = Worktree::create(&root.join("sub")).unwrap();
        assert_eq!(read(wt.path().join("c.txt")), "c1\n");
        std::fs::write(wt.path().join("c.txt"), "c2\n").unwrap();
        wt.finish(true).unwrap();
        assert_eq!(read(root.join("sub/c.txt")), "c2\n");

        let plain = tempfile::tempdir().unwrap();
        assert!(Worktree::create(plain.path()).is_err());
    }
}
