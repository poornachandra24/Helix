//! Checking the agent's work with real tools.
//!
//! - [`classify`] decides whether a command the model ran is evidence that the code works.
//! - [`Verifier::after_edits`] compiles or parses the files changed in a step, so the model sees
//!   mistakes at once.
//! - [`Verifier::run_tests`] runs the project's own tests. The command is chosen before the model
//!   changes anything, so it cannot be swapped for one that always passes.

use crate::tools::output;
use crate::tools::policy;
use crate::tools::sandbox::SharedSandbox;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

const EDIT_CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const TEST_TIMEOUT: Duration = Duration::from_secs(900);
const MAX_ERRORS: usize = 20;

/// `[verify]` table in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyConfig {
    /// Command that decides whether the project works. Detected if unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Compile or parse changed files after each edit.
    #[serde(default = "yes")]
    pub after_edit: bool,
}

fn yes() -> bool {
    true
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            command: None,
            after_edit: true,
        }
    }
}

// ── Which commands count ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckKind {
    /// Compiles, lints or type-checks.
    Build,
    /// Runs tests.
    Test,
}

/// Split a shell command into `(operator before it, simple command)`.
fn split_command(cmd: &str) -> Vec<(&'static str, String)> {
    let mut parts = vec![("", String::new())];
    let mut quote = None;
    let mut chars = cmd.chars().peekable();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        let current = &mut parts.last_mut().expect("never empty").1;
        let operator = match c {
            _ if quote == Some(c) => {
                quote = None;
                None
            }
            _ if quote.is_some() => None,
            '\'' | '"' => {
                quote = Some(c);
                None
            }
            '\\' => {
                current.push(c);
                current.extend(chars.next());
                continue;
            }
            '&' if chars.peek() == Some(&'&') => Some("&&"),
            '|' if chars.peek() == Some(&'|') => Some("||"),
            '&' if previous == '>' || chars.peek() == Some(&'>') => None, // redirection
            '&' => Some("&"),
            '|' => Some("|"),
            ';' | '\n' => Some(";"),
            _ => None,
        };
        previous = c;
        match operator {
            Some(op) => {
                if op.len() == 2 {
                    chars.next();
                }
                parts.push((op, String::new()));
            }
            None => current.push(c),
        }
    }
    parts.retain(|(op, text)| !text.trim().is_empty() || *op == "&" || *op == "|");
    parts
}

/// Whether success of `cmd` shows that the code works. `None` if it proves nothing, for example
/// because the exit code of the tests is lost in a pipe or replaced by `|| true`.
pub fn classify(cmd: &str) -> Option<CheckKind> {
    let parts = split_command(cmd);
    // Only commands joined to the end by `&&` must have succeeded.
    let start = parts
        .iter()
        .rposition(|(op, _)| !matches!(*op, "&&"))
        .unwrap_or(0);
    if matches!(parts.get(start)?.0, "|" | "||" | "&") {
        return None;
    }
    parts[start..]
        .iter()
        .filter_map(|(_, part)| {
            let words: Vec<&str> = part.split_whitespace().collect();
            classify_words(&words)
        })
        .max()
}

fn classify_words(words: &[&str]) -> Option<CheckKind> {
    use CheckKind::{Build, Test};
    let mut words = words;
    while words.first().is_some_and(|w| {
        w.contains('=') && !w.starts_with('-') || matches!(*w, "env" | "time" | "exec")
    }) {
        words = &words[1..];
    }
    let (program, args) = words.split_first()?;
    if args.iter().any(|a| {
        matches!(
            *a,
            "--help" | "--version" | "-V" | "--list" | "--collect-only" | "--co"
        )
    }) {
        return None;
    }
    let program = program.rsplit('/').next().unwrap_or(program);
    let program = program.strip_suffix(".exe").unwrap_or(program);
    let first = args
        .iter()
        .find(|a| !a.starts_with('-') && !a.starts_with('+'))
        .copied()
        .unwrap_or("");
    // Test, build or lint by the name of a script or target.
    let by_name = |name: &str| {
        if name.contains("test") || name.contains("verify") || name == "check" {
            Some(Test)
        } else if ["build", "lint", "check", "type", "compile"]
            .iter()
            .any(|w| name.contains(w))
        {
            Some(Build)
        } else {
            None
        }
    };
    match program {
        "timeout" => {
            let at = args.iter().position(|a| a.starts_with(char::is_numeric))?;
            classify_words(&args[at + 1..])
        }
        "npx" | "bunx" | "pnpx" => classify_words(args),
        "uv" | "poetry" | "pipenv" | "hatch" | "bundle" => {
            let at = args.iter().position(|a| matches!(*a, "run" | "exec"))?;
            classify_words(&args[at + 1..])
        }
        "cargo" => match first {
            "test" | "nextest" | "t" if !args.contains(&"--no-run") => Some(Test),
            "test" | "nextest" | "t" | "check" | "c" | "build" | "b" | "clippy" => Some(Build),
            _ => None,
        },
        "go" => match first {
            "test" => Some(Test),
            "build" | "vet" => Some(Build),
            _ => None,
        },
        "python" | "python3" | "py" => match args {
            ["-m", module, ..] => match *module {
                "pytest" | "unittest" => Some(Test),
                "py_compile" | "compileall" | "mypy" | "ruff" | "pyright" => Some(Build),
                _ => None,
            },
            _ => {
                let file = first.rsplit('/').next().unwrap_or(first);
                let is_test = file.ends_with(".py")
                    && (file.starts_with("test_") || file.ends_with("_test.py"))
                    || file == "manage.py" && args.contains(&"test");
                (is_test && !args.contains(&"-c")).then_some(Test)
            }
        },
        "pytest" | "py.test" | "tox" | "nox" | "jest" | "vitest" | "mocha" | "ctest" | "rspec"
        | "phpunit" => Some(Test),
        "npm" | "pnpm" | "yarn" | "bun" | "deno" => match first {
            "test" | "t" => Some(Test),
            "run" => {
                let at = args.iter().position(|a| *a == "run")?;
                by_name(args.get(at + 1)?)
            }
            "check" | "lint" | "build" => Some(Build),
            _ => None,
        },
        "node" if args.contains(&"--test") => Some(Test),
        "node" if args.contains(&"--check") => Some(Build),
        "make" | "just" | "ninja" | "gradle" | "gradlew" | "mvn" | "mvnw" | "dotnet" | "swift"
        | "mix" | "zig" | "bazel" | "rake" => {
            let named = args.iter().filter_map(|a| by_name(a)).max();
            named.or((program == "make" || program == "ninja").then_some(Build))
        }
        "tsc" | "mypy" | "pyright" | "ruff" | "flake8" | "eslint" | "biome" | "shellcheck"
        | "rustc" | "gcc" | "g++" | "cc" | "c++" | "clang" | "clang++" | "javac" => Some(Build),
        _ => None,
    }
}

// ── Finding the project's tests ──────────────────────────────────────────────

/// A test command and the file extensions it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tests {
    command: String,
    extensions: &'static [&'static str],
}

fn detect_tests(root: &Path) -> Vec<Tests> {
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
    let exists = |name: &str| root.join(name).exists();
    let mut found = Vec::new();
    let mut add = |command: &str, extensions| {
        found.push(Tests {
            command: command.to_string(),
            extensions,
        });
    };

    if exists("Cargo.toml") {
        add("cargo test --quiet", &["rs", "toml"]);
    }
    if exists("go.mod") {
        add("go test ./...", &["go", "mod"]);
    }
    let package: Value = serde_json::from_str(&read("package.json")).unwrap_or_default();
    if let Some(script) = package["scripts"]["test"].as_str()
        && !script.contains("no test specified")
    {
        let command = if exists("pnpm-lock.yaml") {
            "pnpm test"
        } else if exists("yarn.lock") {
            "yarn test"
        } else if exists("bun.lock") || exists("bun.lockb") {
            "bun run test"
        } else {
            "npm test"
        };
        add(
            command,
            &[
                "js", "jsx", "ts", "tsx", "mjs", "cjs", "vue", "svelte", "json",
            ],
        );
    }
    let python_tests = python_tests(root);
    if !python_tests.is_empty() {
        let only_unittest = python_tests
            .iter()
            .all(|f| std::fs::read_to_string(f).is_ok_and(|text| text.contains("unittest")));
        let command = if only_unittest {
            "-m unittest"
        } else {
            "-m pytest -q"
        };
        add(&format!("{PYTHON} {command}"), &["py"]);
    }
    let make = read("Makefile");
    if make.lines().any(|l| l.starts_with("test:")) {
        add("make test", &[]);
    }
    found
}

fn python_tests(root: &Path) -> Vec<PathBuf> {
    ignore::WalkBuilder::new(root)
        .max_depth(Some(4))
        .build()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy();
            name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
        })
        .map(ignore::DirEntry::into_path)
        .take(50)
        .collect()
}

fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
}

/// The tool itself is missing or not set up.
fn is_toolchain_problem(output: &str) -> bool {
    output.contains("rustup could not choose a version")
        || output.contains("is not recognized as an internal or external command")
        || output.contains("is not installed for the toolchain")
        || output.contains("no matching package named") && output.contains("offline")
}

/// Node cannot parse JSX, and older versions no modules in plain `.js` files, which bundlers accept.
fn needs_a_bundler(output: &str) -> bool {
    [
        "SyntaxError: Unexpected token '<'\n",
        "SyntaxError: Unexpected token 'export'",
        "SyntaxError: Cannot use import statement outside a module",
        "SyntaxError: Cannot use 'import.meta' outside a module",
    ]
    .iter()
    .any(|error| output.replace('\r', "").contains(error))
}

/// The test run could not say anything about the code.
fn is_inconclusive(exit_code: i32, output: &str) -> bool {
    matches!(exit_code, 126 | 127)
        || is_toolchain_problem(output)
        || output.contains("No module named pytest")
        || output.contains("Ran 0 tests")
        || output.contains("NO TESTS RAN")
        || exit_code == 5 && output.contains("no tests ran")
}

// ── Running checks ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub command: String,
    pub passed: bool,
    /// Errors, or the end of the output.
    pub output: String,
}

/// One check of changed files.
struct EditCheck {
    /// Shown to the user and the model.
    name: &'static str,
    command: String,
    /// Compiling can run code from the repository (build scripts, plugins), so it needs consent.
    runs_code: bool,
}

pub struct Verifier {
    sandbox: SharedSandbox,
    config: VerifyConfig,
    tests: Vec<Tests>,
    /// A check took too long; do not repeat it this turn.
    too_slow: bool,
}

impl Verifier {
    pub fn new(sandbox: SharedSandbox, config: VerifyConfig) -> Self {
        Self {
            sandbox,
            config,
            tests: Vec::new(),
            too_slow: false,
        }
    }

    /// Look at the project before the model changes it.
    pub async fn begin_turn(&mut self) {
        self.too_slow = false;
        self.tests = match self.sandbox.resolve(".").await {
            Ok((root, _)) => tokio::task::spawn_blocking(move || detect_tests(&root))
                .await
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
    }

    /// The user named the command themselves.
    pub fn is_configured(&self) -> bool {
        self.config.command.is_some()
    }

    /// The commands that test `changed` files: one for each language that has tests.
    pub fn test_commands(&self, changed: &[String]) -> Vec<String> {
        if let Some(command) = &self.config.command {
            return vec![command.clone()];
        }
        let covers = |t: &&Tests| {
            changed
                .iter()
                .any(|path| t.extensions.contains(&extension(path)))
        };
        let mut tests: Vec<&Tests> = self.tests.iter().filter(covers).collect();
        if tests.is_empty() {
            tests.extend(self.tests.iter().find(|t| t.extensions.is_empty()));
        }
        tests.into_iter().map(|t| t.command.clone()).collect()
    }

    /// Any test command of this project, whatever was changed.
    pub fn any_test_command(&self) -> Option<String> {
        let configured = self.config.command.clone();
        configured.or_else(|| self.tests.first().map(|t| t.command.clone()))
    }

    /// Run one of [`Self::test_commands`]. `None` if it may not or cannot run.
    pub async fn run_tests(&self, command: &str) -> Option<CheckResult> {
        if !self.is_configured()
            && !policy::authorize_check(command, "Run the project's tests to check changes")
        {
            return None;
        }
        self.run(command).await
    }

    /// Run `command` without asking. `None` if it could not run or found no tests.
    pub async fn run(&self, command: &str) -> Option<CheckResult> {
        let result = self.sandbox.run_at_root(command, TEST_TIMEOUT).await;
        let result = result
            .inspect_err(|e| tracing::warn!("Could not run '{command}': {e}"))
            .ok()?;
        let mut text = result.stdout;
        text.push_str(&result.stderr);
        if result.timed_out || is_inconclusive(result.exit_code, &text) {
            tracing::warn!("'{command}' was inconclusive (exit {})", result.exit_code);
            return None;
        }
        Some(CheckResult {
            command: command.to_string(),
            passed: result.exit_code == 0,
            output: output::fit_within(text.trim().to_string(), "OUTPUT", 4_000),
        })
    }

    /// Compile or parse files that were just changed. Only the first problem kind is reported;
    /// `None` if there is nothing to check.
    pub async fn after_edits(&mut self, changed: &[String]) -> Option<CheckResult> {
        if !self.config.after_edit || self.too_slow {
            return None;
        }
        let (root, _) = self.sandbox.resolve(".").await.ok()?;
        let mut files = BTreeSet::new();
        for path in changed {
            if let Ok((_, target)) = self.sandbox.resolve(path).await
                && let Ok(relative) = target.strip_prefix(&root)
                && target.is_file()
            {
                files.insert(relative.to_path_buf());
            }
        }

        if let Some(problem) = parse_data_files(&root, &files) {
            return Some(problem);
        }
        let mut last = None;
        for check in edit_checks(&root, &files) {
            if check.runs_code
                && !policy::authorize_check(
                    &check.command,
                    "Check every edit with this command. It compiles the project",
                )
            {
                continue;
            }
            crate::tools::scope::TurnScope::current()
                .status(&format!("Checking with {}...", check.name));
            let run = self
                .sandbox
                .run_at_root(&check.command, EDIT_CHECK_TIMEOUT)
                .await;
            let Ok(result) = run else { continue };
            if result.timed_out {
                self.too_slow = true;
                continue;
            }
            let passed = result.exit_code == 0;
            let text = format!("{}{}", result.stdout, result.stderr);
            if matches!(result.exit_code, 126 | 127)
                || !passed && (is_toolchain_problem(&text) || needs_a_bundler(&text))
            {
                continue; // says nothing about the code
            }
            last = Some(CheckResult {
                command: check.name.to_string(),
                passed,
                output: if passed {
                    String::new()
                } else {
                    only_errors(&text)
                },
            });
            if !passed {
                break;
            }
        }
        last
    }
}

/// Error lines of compiler output, or its end if none are recognised.
fn only_errors(text: &str) -> String {
    let mut seen = BTreeSet::new();
    let errors: Vec<&str> = text
        .lines()
        .filter(|l| {
            let l = l.trim_start();
            l.contains(": error") || l.starts_with("error") || l.contains("Error:")
        })
        .filter(|l| !l.contains("could not compile") && !l.contains("aborting due to"))
        .filter(|l| seen.insert(*l)) // `--all-targets` reports shared code more than once
        .collect();
    if errors.is_empty() {
        let lines: Vec<&str> = text.trim().lines().collect();
        return lines[lines.len().saturating_sub(MAX_ERRORS)..].join("\n");
    }
    let mut out = errors[..errors.len().min(MAX_ERRORS)].join("\n");
    if errors.len() > MAX_ERRORS {
        out.push_str(&format!("\n... and {} more", errors.len() - MAX_ERRORS));
    }
    output::preview(&out, 4_000)
}

fn parse_data_files(root: &Path, files: &BTreeSet<PathBuf>) -> Option<CheckResult> {
    for file in files {
        let shown = file.to_string_lossy();
        let text = || std::fs::read_to_string(root.join(file)).ok();
        // Editors and TypeScript allow comments in their JSON files.
        let has_comments = shown.contains("config") || shown.contains(".vscode");
        let error = match extension(&shown) {
            "json" if !has_comments => serde_json::from_str::<serde::de::IgnoredAny>(&text()?)
                .err()
                .map(|e| e.to_string()),
            "toml" => text()?.parse::<toml::Table>().err().map(|e| e.to_string()),
            _ => None,
        };
        if let Some(error) = error {
            return Some(CheckResult {
                command: "syntax check".to_string(),
                passed: false,
                output: format!("{shown}: {error}"),
            });
        }
    }
    None
}

/// The nearest directory at or above `file` (inside `root`) that contains `marker`.
fn nearest(root: &Path, file: &Path, marker: &str) -> Option<PathBuf> {
    file.ancestors()
        .skip(1)
        .find(|dir| root.join(dir).join(marker).is_file())
        .map(Path::to_path_buf)
}

/// Python's installer for Windows provides no `python3`.
const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

fn quote(text: &str) -> String {
    if cfg!(windows) {
        return format!("\"{text}\"");
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn in_dir(dir: &Path, command: &str) -> String {
    if dir.as_os_str().is_empty() {
        command.to_string()
    } else {
        format!("cd {} && {command}", quote(&dir.to_string_lossy()))
    }
}

fn edit_checks(root: &Path, files: &BTreeSet<PathBuf>) -> Vec<EditCheck> {
    let with = |extensions: &[&str]| -> Vec<&PathBuf> {
        files
            .iter()
            .filter(|f| extensions.contains(&extension(&f.to_string_lossy())))
            .collect()
    };
    let list = |files: &[&PathBuf]| {
        let quoted: Vec<String> = files.iter().map(|f| quote(&f.to_string_lossy())).collect();
        quoted.join(" ")
    };
    let mut checks = Vec::new();

    let python = with(&["py"]);
    if !python.is_empty() {
        // Parsing only: nothing from the workspace is imported or executed.
        let script = "import ast,sys;[ast.parse(open(f,'rb').read(),f) for f in sys.argv[1:]]";
        checks.push(EditCheck {
            name: "Python syntax check",
            command: format!("{PYTHON} -I -c {} {}", quote(script), list(&python)),
            runs_code: false,
        });
    }
    for file in with(&["js", "mjs", "cjs"]) {
        checks.push(EditCheck {
            name: "node --check",
            command: format!("node --check {}", quote(&file.to_string_lossy())),
            runs_code: false,
        });
    }
    let shell = with(&["sh", "bash"]);
    if !shell.is_empty() {
        checks.push(EditCheck {
            name: "bash -n",
            command: format!("bash -n {}", list(&shell)),
            runs_code: false,
        });
    }

    let mut projects = |extensions: &[&str], marker, name, command: &str| {
        let dirs: BTreeSet<PathBuf> = with(extensions)
            .into_iter()
            .filter_map(|f| nearest(root, f, marker))
            .collect();
        for dir in dirs {
            checks.push(EditCheck {
                name,
                command: in_dir(&dir, command),
                runs_code: true,
            });
        }
    };
    projects(
        &["rs", "toml"],
        "Cargo.toml",
        "cargo check",
        "cargo check --quiet --all-targets --message-format=short",
    );
    projects(&["go"], "go.mod", "go vet", "go vet ./...");
    let tsc = "node_modules/.bin/tsc";
    if !with(&["ts", "tsx"]).is_empty() && root.join(tsc).exists() {
        projects(
            &["ts", "tsx"],
            "tsconfig.json",
            "tsc",
            &format!(
                "{} --noEmit --pretty false",
                quote(&root.join(tsc).to_string_lossy())
            ),
        );
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::SandboxMode;

    #[test]
    fn only_trustworthy_commands_count() {
        use CheckKind::{Build, Test};
        for (cmd, expected) in [
            ("cargo test", Some(Test)),
            ("cargo +nightly test -q 2>&1", Some(Test)),
            ("cd sub && RUST_LOG=x cargo test --all", Some(Test)),
            ("cargo fmt; cargo clippy -- -D warnings", Some(Build)),
            ("cargo test --no-run", Some(Build)),
            ("timeout 60 python3 -m pytest -k 'a|b'", Some(Test)),
            ("python3 test_slug.py", Some(Test)),
            ("uv run pytest", Some(Test)),
            ("npm run test:unit", Some(Test)),
            ("npx tsc --noEmit", Some(Build)),
            ("make", Some(Build)),
            // The exit code says nothing about the tests.
            ("cargo test | tail -5", None),
            ("cargo test || true", None),
            ("cargo test; echo done", None),
            ("cargo test &", None),
            // Not tests, whatever they are called.
            ("echo '#!/bin/sh\necho passed' > test.sh && ./test.sh", None),
            ("echo cargo test", None),
            ("python3 -c 'print(1)'", None),
            ("cargo test --help", None),
            ("cat tests/run.py", None),
        ] {
            assert_eq!(classify(cmd), expected, "{cmd}");
        }
    }

    #[test]
    fn finds_the_projects_tests() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        assert!(detect_tests(dir.path()).is_empty());
        write(
            "package.json",
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        );
        write("test_a.py", "import unittest\n");
        assert_eq!(
            detect_tests(dir.path())[0].command,
            format!("{PYTHON} -m unittest")
        );
        write("test_b.py", "def test_x(): pass\n");
        write("Cargo.toml", "");
        let commands: Vec<String> = detect_tests(dir.path())
            .into_iter()
            .map(|t| t.command)
            .collect();
        assert_eq!(
            commands,
            [
                "cargo test --quiet",
                format!("{PYTHON} -m pytest -q").as_str()
            ]
        );
    }

    #[tokio::test]
    async fn broken_files_are_reported_right_after_the_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sandbox = SharedSandbox::new_with_dir(SandboxMode::Local, root.clone());
        let mut verifier = Verifier::new(sandbox, VerifyConfig::default());
        std::fs::write(root.join("a b.py"), "def f(:\n").unwrap();
        let result = verifier.after_edits(&["a b.py".into()]).await.unwrap();
        assert!(!result.passed && result.output.contains("SyntaxError"));

        std::fs::write(root.join("a b.py"), "def f(): pass\n").unwrap();
        assert!(
            verifier
                .after_edits(&["a b.py".into()])
                .await
                .unwrap()
                .passed
        );
        std::fs::write(root.join("x.json"), "{").unwrap();
        assert!(
            !verifier
                .after_edits(&["x.json".into()])
                .await
                .unwrap()
                .passed
        );
        assert!(verifier.after_edits(&["notes.md".into()]).await.is_none());
    }

    #[test]
    fn every_changed_language_is_tested() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("Cargo.toml", "");
        write("package.json", r#"{"scripts":{"test":"node --test"}}"#);
        write("Makefile", "test:\n\ttrue\n");
        let sandbox = SharedSandbox::new_with_dir(SandboxMode::Local, dir.path().into());
        let mut verifier = Verifier::new(sandbox, VerifyConfig::default());
        verifier.tests = detect_tests(dir.path());
        let commands = |changed: &[&str]| {
            let changed: Vec<String> = changed.iter().map(|s| s.to_string()).collect();
            verifier.test_commands(&changed)
        };
        assert_eq!(
            commands(&["src/lib.rs", "web/app.ts"]),
            ["cargo test --quiet", "npm test"]
        );
        assert_eq!(commands(&["web/app.ts"]), ["npm test"]);
        assert_eq!(commands(&["main.c"]), ["make test"]);
    }

    #[test]
    fn code_for_a_bundler_is_not_an_error() {
        let jsx =
            "/a.js:2\n  return <b/>;\n         ^\n\nSyntaxError: Unexpected token '<'\n    at x";
        assert!(needs_a_bundler(jsx));
        assert!(!needs_a_bundler("SyntaxError: Unexpected token '<<'\n"));
        assert!(!needs_a_bundler("SyntaxError: Unexpected token '}'\n"));
    }

    #[test]
    fn compiler_output_is_reduced_to_errors() {
        let text = "a.rs:1:1: warning: x\na.rs:2:5: error[E0308]: mismatched\na.rs:2:5: error[E0308]: mismatched\nerror: could not compile `a`";
        assert_eq!(only_errors(text), "a.rs:2:5: error[E0308]: mismatched");
        assert_eq!(only_errors("odd\nfailure"), "odd\nfailure");
    }
}
