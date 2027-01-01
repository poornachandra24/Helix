//! Isolated git worktrees for `sandbox_mode = "worktree"`.
//!
//! A turn works on a copy of the repository that starts from the user's *current* files,
//! including uncommitted and untracked ones. Afterwards the agent's changes are merged back file
//! by file. A file the user touched in the meantime is never overwritten: the merge stops being
//! automatic for that file and the worktree is kept so nothing is lost.

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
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

/// Copy a file, symlink or directory, replacing whatever file is at `dest`.
fn copy_entry(src: &Path, dest: &Path) -> Result<()> {
    if is_directory(src) {
        std::fs::create_dir_all(dest)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_entry(&entry.path(), &dest.join(entry.file_name()))?;
        }
        return Ok(());
    }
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

fn is_directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o100 != 0)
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
    /// Files among `applied` that git ignores, as they were before.
    pub(super) ignored: IgnoredFiles,
}

/// Files that git ignores, by path in the repository, with their contents at the start (`None` if
/// they did not exist). Git does not report changes to these, so they are remembered here.
pub(super) type IgnoredFiles = BTreeMap<String, Option<Vec<u8>>>;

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
                "Merged {} file(s). Your version was kept of: {}. The agent's is in {dir} (branch '{branch}')",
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
    ignored: IgnoredFiles,
    /// Those that the agent wrote with the file tools.
    written: BTreeSet<String>,
}

/// The time alone is not enough: some clocks only count microseconds, and projects with the same
/// folder name share the directory for worktrees.
fn unique_branch() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("helix-agent-{nanos:x}-{:x}-{count:x}", std::process::id())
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

        let branch = unique_branch();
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
            ignored: IgnoredFiles::new(),
            written: BTreeSet::new(),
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

        // Ignored files that builds commonly need. Commands may clean them up or replace them in
        // the copy, so only changes made with the file tools are merged.
        for file in [".env", "mcp_config.json", ".cargo/config.toml"] {
            let src = self.workspace_in(&self.repo_root).join(file);
            let dest = self.path().join(file);
            if src.is_file() && !dest.exists() {
                copy_entry(&src, &dest)?;
                if let Some(path) = self.ignored_path(&dest) {
                    self.ignored.insert(path, fingerprint(&dest));
                }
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

    /// Call before writing to `file` in the worktree. If git ignores it, git will not report the
    /// change, so what is there now is kept for the merge.
    pub(super) fn remember_ignored(&mut self, file: &Path) {
        if let Some(path) = self.ignored_path(file) {
            self.ignored
                .entry(path.clone())
                .or_insert_with(|| fingerprint(file));
            self.written.insert(path);
        }
    }

    /// The path of `file` in the repository, if git ignores it.
    fn ignored_path(&self, file: &Path) -> Option<String> {
        let root = self.root.canonicalize().unwrap_or(self.root.clone());
        let relative = [self.root.as_path(), &super::sandbox::plain(root)]
            .iter()
            .find_map(|root| file.strip_prefix(root).ok().map(Path::to_path_buf));
        let path = relative?.to_string_lossy().replace('\\', "/");
        let args = ["check-ignore", "-q", "--", &path];
        git(&self.root, &args).is_ok().then_some(path)
    }

    /// Ignored files that were merged into this worktree from a copy of it.
    pub(super) fn adopt_ignored(&mut self, files: IgnoredFiles) {
        for (path, before) in files {
            self.ignored.entry(path.clone()).or_insert(before);
            self.written.insert(path);
        }
    }

    /// Deleted ones do not count: nothing could bring the user's file back.
    fn changed_ignored(&self) -> impl Iterator<Item = &String> {
        self.ignored
            .iter()
            .filter(|(path, before)| {
                let now = fingerprint(&self.root.join(path));
                now.is_some() && now != **before
            })
            .map(|(path, _)| path)
    }

    /// The topmost part of `path` that is a directory on one side and a file on the other.
    fn changed_kind(&self, path: &str) -> Option<String> {
        let mut part = PathBuf::new();
        for component in Path::new(path).components() {
            part.push(component);
            let (theirs, ours) = (self.root.join(&part), self.repo_root.join(&part));
            if theirs.symlink_metadata().is_ok()
                && ours.symlink_metadata().is_ok()
                && is_directory(&theirs) != is_directory(&ours)
            {
                return Some(part.to_string_lossy().replace('\\', "/"));
            }
        }
        None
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
        let mut paths = nul_list(&git(&self.root, &args)?);
        let ignored = self.changed_ignored().filter(|path| !paths.contains(path));
        let ignored: Vec<String> = ignored.cloned().collect();
        paths.extend(ignored);
        Ok(paths)
    }

    /// Apply the agent's changes to the user's files. Where both sides changed a file, the
    /// changes are combined if they do not overlap; otherwise the user's version stays.
    fn merge_back(&self) -> Result<MergeReport> {
        let mut report = MergeReport::default();
        // Decided before anything is changed, so that no directory is merged halfway.
        let changed: Vec<(String, Option<String>)> = self
            .changed_paths()?
            .into_iter()
            .map(|path| {
                let kind = self.changed_kind(&path);
                (path, kind)
            })
            .collect();
        for (path, changed_kind) in changed {
            if let Some(whole) = changed_kind {
                if !report.conflicts.contains(&whole) {
                    report.conflicts.push(whole);
                }
                continue;
            }
            let theirs = self.root.join(&path);
            let ours = self.repo_root.join(&path);
            // A repository that the agent cloned or created. Git lists it as one entry.
            if is_directory(&theirs) || is_directory(&ours) {
                if ours.symlink_metadata().is_ok() {
                    report.conflicts.push(path);
                } else {
                    copy_entry(&theirs, &ours)?;
                    report.applied.push(path);
                }
                continue;
            }
            let current = fingerprint(&ours);
            if current == fingerprint(&theirs) {
                if self.carry_mode(&path, &theirs, &ours)? {
                    report.applied.push(path);
                }
                continue;
            }
            if self.ignored.contains_key(&path) && !self.written.contains(&path) {
                report.conflicts.push(path);
                continue;
            }
            let baseline = match self.ignored.get(&path) {
                Some(before) => before.clone(),
                None => self.baseline_bytes(&path),
            };
            if current != baseline {
                match baseline.and_then(|base| combine(&ours, &base, &theirs)) {
                    Some(merged) => {
                        std::fs::write(&ours, merged)?;
                        self.carry_mode(&path, &theirs, &ours)?;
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
        for (path, before) in &self.ignored {
            if report.applied.contains(path) {
                report.ignored.insert(path.clone(), before.clone());
            }
        }
        Ok(report)
    }

    /// Make the user's file executable, or stop it from being so, if the agent did that to its
    /// copy. Returns whether something changed.
    #[cfg(unix)]
    fn carry_mode(&self, path: &str, theirs: &Path, ours: &Path) -> Result<bool> {
        use std::os::unix::fs::PermissionsExt;
        let executable = is_executable(theirs);
        if !theirs.symlink_metadata().is_ok_and(|m| m.is_file())
            || executable == is_executable(ours)
        {
            return Ok(false);
        }
        let entry = git(&self.root, &["ls-tree", &self.baseline, "--", path])?;
        if !entry.is_empty() && executable == entry.starts_with(b"100755") {
            return Ok(false); // the user changed it
        }
        let mut permissions = ours.metadata()?.permissions();
        let mode = permissions.mode();
        permissions.set_mode(if executable {
            mode | (mode & 0o444) >> 2
        } else {
            mode & !0o111
        });
        std::fs::set_permissions(ours, permissions)?;
        Ok(true)
    }

    #[cfg(not(unix))]
    fn carry_mode(&self, _path: &str, _theirs: &Path, _ours: &Path) -> Result<bool> {
        Ok(false)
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
        let changed = self
            .changed_paths()
            .with_context(|| format!("Unfinished work is kept in {}", self.root.display()))?;
        if changed.is_empty() {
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
    fn ignored_files_the_agent_wrote_are_merged() {
        let (_d, root) = repo();
        std::fs::write(root.join(".gitignore"), ".env\n*.local\n").unwrap();
        std::fs::write(root.join(".env"), "A=1\n").unwrap();
        std::fs::write(root.join("mine.local"), "user\n").unwrap();
        let mut wt = Worktree::create(&root).unwrap();
        wt.remember_ignored(&wt.path().join(".env"));
        std::fs::write(wt.path().join(".env"), "A=1\nB=2\n").unwrap();
        for name in ["new.local", "mine.local", "a.txt"] {
            let file = wt.path().join(name);
            wt.remember_ignored(&file);
            std::fs::write(file, "agent\n").unwrap();
        }
        let report = wt.finish(true).unwrap();
        assert_eq!(report.applied, ["a.txt", ".env", "new.local"]);
        // It exists, and the agent did not know.
        assert_eq!(report.conflicts, ["mine.local"]);
        assert_eq!(report.ignored.len(), 2);
        assert_eq!(read(root.join(".env")), "A=1\nB=2\n");
        assert_eq!(read(root.join("new.local")), "agent\n");
        assert_eq!(read(root.join("mine.local")), "user\n");
        assert!(report.kept.unwrap().1.join("mine.local").exists());

        // The user's own change to an ignored file is no change of the agent.
        let wt = Worktree::create(&root).unwrap();
        std::fs::write(root.join(".env"), "A=2\n").unwrap();
        let report = wt.finish(true).unwrap();
        assert!(report.applied.is_empty() && report.conflicts.is_empty());
        assert_eq!(read(root.join(".env")), "A=2\n");
    }

    #[test]
    fn worktrees_made_at_the_same_moment_have_different_names() {
        let names: std::collections::HashSet<String> = (0..1000).map(|_| unique_branch()).collect();
        assert_eq!(names.len(), 1000);
        let count = |name: &String| name.rsplit('-').next().unwrap().to_string();
        let counts: std::collections::HashSet<String> = names.iter().map(count).collect();
        assert_eq!(counts.len(), 1000, "must not depend on the clock");
    }

    #[test]
    fn commands_cannot_delete_or_replace_ignored_files_of_the_user() {
        let (_d, root) = repo();
        std::fs::write(root.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(root.join(".env"), "KEY=mine\n").unwrap();

        let mut wt = Worktree::create(&root).unwrap();
        wt.remember_ignored(&wt.path().join(".env"));
        git(&wt.path(), &["clean", "-fdxq"]).unwrap();
        assert!(!wt.path().join(".env").exists());
        assert!(wt.finish(true).unwrap().message().is_none());
        assert_eq!(read(root.join(".env")), "KEY=mine\n");

        let wt = Worktree::create(&root).unwrap();
        std::fs::write(wt.path().join(".env"), "KEY=example\n").unwrap();
        let report = wt.finish(true).unwrap();
        assert!(report.message().unwrap().contains(".env"));
        assert_eq!(read(root.join(".env")), "KEY=mine\n");
        assert_eq!(read(report.kept.unwrap().1.join(".env")), "KEY=example\n");
    }

    #[test]
    fn a_directory_replaced_by_a_file_is_one_conflict() {
        let (_d, root) = repo();
        let wt = Worktree::create(&root).unwrap();
        let path = wt.path();
        std::fs::remove_dir_all(path.join("sub")).unwrap();
        std::fs::write(path.join("sub"), "file\n").unwrap();
        std::fs::remove_file(path.join("a.txt")).unwrap();
        std::fs::create_dir(path.join("a.txt")).unwrap();
        std::fs::write(path.join("a.txt/x"), "x\n").unwrap();
        std::fs::write(path.join("b.txt"), "agent\n").unwrap();
        let report = wt.finish(true).unwrap();
        assert_eq!(report.applied, ["b.txt"]);
        assert_eq!(report.conflicts, ["a.txt", "sub"]);
        assert_eq!(read(root.join("a.txt")), "a1\n");
        assert_eq!(read(root.join("sub/c.txt")), "c1\n");
    }

    #[test]
    fn repositories_the_agent_cloned_are_merged() {
        let (_d, root) = repo();
        let wt = Worktree::create(&root).unwrap();
        // Git takes the canonical form of a Windows path for the address of a server.
        let source = crate::tools::sandbox::plain(root.clone());
        let source = source.to_string_lossy().into_owned();
        git(&wt.path(), &["clone", "-q", &source, "vendor/lib"]).unwrap();
        let report = wt.finish(true).unwrap();
        assert_eq!(report.applied, ["vendor/lib"]);
        assert_eq!(read(root.join("vendor/lib/a.txt")), "a1\n");
        assert!(root.join("vendor/lib/.git").is_dir());
    }

    #[test]
    #[cfg(unix)]
    fn executable_bits_are_merged() {
        use std::os::unix::fs::PermissionsExt;
        let set = |path: PathBuf, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let (_d, root) = repo();
        let wt = Worktree::create(&root).unwrap();
        set(wt.path().join("a.txt"), 0o755);
        set(root.join("b.txt"), 0o755);
        std::fs::write(wt.path().join("sub/c.txt"), "agent\n").unwrap();
        let report = wt.finish(true).unwrap();
        assert_eq!(report.applied, ["a.txt", "sub/c.txt"]);
        assert!(is_executable(&root.join("a.txt")));
        assert!(is_executable(&root.join("b.txt")), "set by the user");
        assert!(!is_executable(&root.join("sub/c.txt")));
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
