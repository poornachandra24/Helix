# Helix Security & Privacy Policy

This document outlines the security architecture, the automated security checks built into our CI/CD pipeline, and the guidelines for reporting security vulnerabilities.

## 1. Automated Security Gates (CI/CD)

Pull requests and commits to `main` are checked by GitHub Actions:

* **Static Application Security Testing (SAST):** `clippy` runs with all warnings treated as errors. It finds common mistakes; it is not a dedicated security scanner.
* **Dependency Audits:** `cargo audit` checks the crates in `Cargo.lock` for known vulnerabilities. Exceptions are listed with a reason in `.cargo/audit.toml`.

* **Tests:** Unit tests and end-to-end tests run on Linux, macOS and Windows. A release is published only after they pass.
* **Weekly Audit:** `cargo audit` also runs on a schedule and opens an issue for new advisories.
* **Pinned Actions:** Third-party actions are pinned to a commit and get read-only access unless a job needs more.

Pull requests that only touch Markdown files, `docs/` or the license skip these checks. Any change to a Rust file runs all of them. Helix has not had an independent security audit.

---

## 2. Secure Coding Guidelines

To minimize the project's attack surface, Helix adheres to the following secure coding principles:

* **Little Unsafe Rust:** `unsafe` is used only for a few calls to the C library in `src/lib.rs` and to set environment variables in tests. New uses need a reason and a review.
* **Minimal Dependencies:** New dependencies need a reason, and unused ones are removed.
* **Explicit Consent:** Every tool call passes one policy check (`src/tools/policy.rs`). Anything that changes something needs your approval, a standing rule or autonomous mode. A missing terminal is never taken as consent.

---

## 3. What Protects You, and What Does Not

**Consent** decides whether a call may run:

1. `deny` rules in `config.toml` always win, also with `--yes`.
2. `allow` rules, and approvals given for the session, run without asking.
3. `--yes`, `/auto on`, `HELIX_YES` and `NON_INTERACTIVE` skip the remaining questions.
4. Otherwise you are asked. Without a terminal the call is refused.

A **swarm** asks once, showing its plan. Subagents then edit and run commands in their own copy without asking again; `deny` rules still apply. The copy protects your files from mistakes, but in `local` and `worktree` mode their commands can read the rest of the machine, as any approved command can, and change it where write confinement is not available.

**Checks** that run project code (`cargo check`, tests) ask once per session; `--yes` covers them. Parsers for changed files run without asking.

Rules have the form `tool` or `tool:pattern`, where `*` matches any text and the pattern is compared with the command, path or URL. An `allow` pattern for `bash` never matches a command that chains, pipes, redirects or substitutes (`cargo test; rm …`), unless it is that exact command. `deny` rules for `read_file` also apply to `grep` and `run_python`. Paths in rules may be relative to the workspace, absolute or start with `~/`, and apply however the model writes the path, including `/workspace/...` in `docker` mode. Approving one exact command for the session approves only that text: a `*` in it is no wildcard. `deny` rules for `read_file` do not stop an approved shell command from reading the same file, so treat them as a guard against mistakes.

**Containment** decides what a call can reach:

| Mode | File tools | Shell commands |
|---|---|---|
| `local` | Workspace only | Run as you, on your machine; writes are confined on Linux |
| `worktree` | A copy of the repository. Your own files ignored by git, such as `.env`, are never deleted, and only replaced by what the agent writes with its file tools | Run as you, starting in the copy; writes are confined on Linux |
| `docker` | Workspace only | In a container with only the workspace mounted; the network is available |
| `wasm` | A jail directory | No shell; WebAssembly modules under `wasmi` |

**Write confinement (`confine.rs`):** On Linux with Landlock (kernel 5.19 or newer) the kernel stops commands and everything they start from writing outside the workspace, its git directory, temporary directories, package caches and the directories in `[confine] writable`. `sudo` does not work inside it. It does **not** limit reading files or the network, so an approved command can still read your keys and send them somewhere. The workspace's own `.git` directory and package caches are writable, so a command can still plant code there. On macOS, Windows and older kernels commands are not confined; the start screen shows whether it is active. MCP servers are not confined.

`run_python` is an interpreter inside Helix without file, network or process access, apart from reading workspace files that no rule denies. It is limited to 5 seconds and 256 MB.

`wasmi` has a known open advisory (RUSTSEC-2026-0482). Do not rely on `wasm` mode as the only protection against hostile modules.

**MCP servers** run as you, outside any sandbox. A project's `mcp_config.json` is ignored until you approve its exact contents, including the environment variables it sets, and `--yes` does not count as approval. MCP tools ask before each call unless the server marks them read-only.

**Prompt injection:** Files, command output and web pages may contain text meant to steer the model. The system prompt tells it to ignore such instructions, which helps but is not a guarantee. Use `docker` mode and keep approvals on for untrusted repositories. `AGENTS.md` and similar files are read as instructions by design.

**Tracing** is off by default. When it is on, prompts, tool arguments and tool output are sent to Logfire. Known credential formats are masked first, as in the logs; everything else is sent as it is.

**Local data:** The configuration file, session logs and summaries are readable by you only (`0600`). Logs are redacted for known credential formats before writing; unknown formats are kept as they are. Memory and the facts in `/ontology` are separated by workspace, apart from facts marked as global.

---

## 4. Reporting a Vulnerability

If you discover a security vulnerability in Helix, please report it responsibly:

* **Do not open a public issue.**
* Use the [private reporting form](https://github.com/poornachandra24/Helix/security/advisories/new) with:
  * A description of the vulnerability.
  * Steps or a proof-of-concept script to reproduce the issue.
  * Potential impact.
* The maintainers will respond as soon as they can and work with you on a fix.
* Once resolved, credit will be given in the release notes and advisory.
