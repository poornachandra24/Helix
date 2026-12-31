//! Keeps shell commands from writing outside the workspace.
//!
//! On Linux with Landlock (kernel 5.19 or newer), commands in the `local` and `worktree` modes may
//! only write to the workspace, its git directory, temporary directories and package caches. They
//! can still read files and use the network. The kernel enforces this for the command and all
//! processes it starts. On other systems commands run unconfined.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use tokio::process::{Child, Command};

/// `[confine]` table in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ConfineConfig {
    pub enabled: bool,
    /// More directories that commands may write to. `~` stands for the home directory.
    pub writable: Vec<String>,
}

impl Default for ConfineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            writable: Vec::new(),
        }
    }
}

static CONFIG: RwLock<Option<ConfineConfig>> = RwLock::new(None);

pub fn set_config(config: ConfineConfig) {
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = Some(config);
}

fn config() -> ConfineConfig {
    let config = CONFIG.read().unwrap_or_else(|e| e.into_inner());
    config.clone().unwrap_or_default()
}

/// Whether commands on this machine are confined.
pub fn is_active() -> bool {
    config().enabled && !super::sandbox::allows_outside_workspace() && is_supported()
}

/// Added to the output of a command that was probably stopped by the confinement.
pub const HINT: &str = "[Helix lets commands write only to the workspace, temporary directories and package caches, and `sudo` does not work. If this command needs more, tell the user: they can add a directory to `writable` under `[confine]` in config.toml, or run the command themselves.]";

pub fn looks_blocked(stderr: &str) -> bool {
    ["Permission denied", "EACCES", "no new privileges"]
        .iter()
        .any(|sign| stderr.contains(sign))
}

/// Directories and files that commands run in `dir` may write to.
fn writable_paths(dir: &Path, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = vec![dir.to_path_buf(), "/dev".into(), "/proc".into()];
    paths.extend(["/tmp", "/var/tmp"].map(PathBuf::from));
    paths.push(std::env::temp_dir());
    paths.extend(repository_paths(dir));
    paths.extend_from_slice(extra);

    let variable = |name: &str| std::env::var_os(name).map(PathBuf::from);
    paths.extend(
        [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "GOCACHE",
            "GOMODCACHE",
            "UV_CACHE_DIR",
            "PIP_CACHE_DIR",
            "npm_config_cache",
        ]
        .into_iter()
        .filter_map(variable),
    );
    if let Some(dirs) = directories::BaseDirs::new() {
        let home = dirs.home_dir();
        paths.extend(
            [
                ".cache",
                ".npm",
                ".yarn",
                ".pnpm-store",
                ".local/share/pnpm",
                ".local/share/uv",
                ".bun/install/cache",
                "go/pkg",
                ".gradle",
                ".m2/repository",
                ".nuget/packages",
            ]
            .map(|name| home.join(name)),
        );
        // Not the whole directory: it holds installed programs and cargo's configuration.
        let cargo = variable("CARGO_HOME").unwrap_or_else(|| home.join(".cargo"));
        paths.extend(
            [
                "registry",
                "git",
                ".package-cache",
                ".package-cache-mutate",
                ".global-cache",
            ]
            .map(|name| cargo.join(name)),
        );
        paths.extend(
            config()
                .writable
                .iter()
                .map(|path| match path.strip_prefix("~") {
                    Some(rest) => home.join(rest.trim_start_matches('/')),
                    None => PathBuf::from(path),
                }),
        );
    }
    paths
}

/// The top of the checkout containing `dir`, and where git keeps its data if that is elsewhere.
fn repository_paths(dir: &Path) -> Vec<PathBuf> {
    let Some(top) = dir.ancestors().find(|a| a.join(".git").exists()) else {
        return Vec::new();
    };
    let mut paths = vec![top.to_path_buf()];
    // In a worktree or submodule `.git` is a file pointing to the real directory.
    if let Ok(text) = std::fs::read_to_string(top.join(".git"))
        && let Some(git_dir) = text.trim().strip_prefix("gitdir: ")
    {
        let git_dir = top.join(git_dir);
        if let Ok(common) = std::fs::read_to_string(git_dir.join("commondir")) {
            paths.push(git_dir.join(common.trim()));
        }
        paths.push(git_dir);
    }
    paths
}

#[cfg(target_os = "linux")]
mod landlocked {
    use landlock::{
        ABI, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreated,
        RulesetCreatedAttr, path_beneath_rules,
    };
    use std::path::PathBuf;

    fn ruleset() -> Result<RulesetCreated, landlock::RulesetError> {
        // Without REFER the kernel forbids moving files between directories, which breaks builds.
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::Refer)?
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(AccessFs::from_write(ABI::V3))?
            .create()
    }

    pub fn is_supported() -> bool {
        static SUPPORTED: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| ruleset().is_ok());
        *SUPPORTED
    }

    /// Restrict the calling thread and everything it starts from now on, for good.
    pub fn restrict_thread(writable: &[PathBuf]) -> Result<(), landlock::RulesetError> {
        ruleset()?
            .add_rules(path_beneath_rules(writable, AccessFs::from_write(ABI::V3)))?
            .restrict_self()?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
use landlocked::is_supported;

#[cfg(not(target_os = "linux"))]
fn is_supported() -> bool {
    false
}

/// Start `command` in `dir`, confined if possible. `extra` may be written to as well.
pub fn spawn(command: &mut Command, dir: &Path, extra: &[PathBuf]) -> std::io::Result<Child> {
    #[cfg(target_os = "linux")]
    if is_active() {
        let writable = writable_paths(dir, extra);
        let runtime = tokio::runtime::Handle::current();
        // The restriction belongs to a thread and is inherited by its children, so a thread that
        // only starts this command leaves Helix itself unrestricted.
        return std::thread::scope(|scope| {
            let starter = scope.spawn(|| {
                landlocked::restrict_thread(&writable).map_err(std::io::Error::other)?;
                let _runtime = runtime.enter();
                command.spawn()
            });
            starter
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("could not start the command")))
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (writable_paths, dir, extra);
    command.spawn()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_may_write_to_the_repository_it_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        let (main, copy) = (
            dir.path().join("main/.git/worktrees/c"),
            dir.path().join("c"),
        );
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(copy.join("sub")).unwrap();
        std::fs::write(copy.join(".git"), format!("gitdir: {}\n", main.display())).unwrap();
        std::fs::write(main.join("commondir"), "../..\n").unwrap();
        let paths = repository_paths(&copy.join("sub"));
        assert_eq!(paths, [copy, main.join("../.."), main]);
        assert!(repository_paths(Path::new("/dev")).is_empty());
    }
}
