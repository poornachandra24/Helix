# Security

Helix has not had an independent security audit.

## Approval

Helix decides in this order whether a call may run:

1. `deny` rules in `config.toml` always win, even with `--yes`.
2. `allow` rules and approvals you gave since starting Helix let a call run without asking.
3. `--yes`, `/auto on`, `HELIX_YES` and `NON_INTERACTIVE` skip the remaining questions.
4. Otherwise Helix asks. Without a terminal, the call is refused.

Checks that run project code, such as `cargo check` or tests, ask once. Parsers for changed files do not ask.

A swarm asks once and shows its plan. Its agents then edit and run commands in their own copies without asking again. Deny rules still apply.

### Rules

A rule is `tool` or `tool:pattern`. `*` matches any text. The pattern is compared with the command, path or URL.

- Paths can be relative to the workspace, absolute or start with `~/`. A rule applies however the model writes the path.
- An `allow` rule for `bash` does not match commands that chain, pipe or redirect, such as `cargo test; rm file`, unless the rule is that exact command.
- `deny` rules for `read_file` also apply to `grep` and `run_python`. They do not stop an approved shell command from reading the file, so treat them as protection against mistakes.
- If you approve one exact command, only that text is approved.

## Sandboxes

| Mode | File tools | Shell commands |
|---|---|---|
| `local` | Workspace only | Run as you, on your machine; writes are confined on Linux |
| `worktree` | A copy of the repository. Your own files ignored by git, such as `.env`, are never deleted, and only replaced by what the agent writes with its file tools | Run as you, starting in the copy; writes are confined on Linux |
| `docker` | Workspace only | In a container with only the workspace mounted; the network is available |
| `wasm` | A jail directory | No shell; WebAssembly modules under `wasmi` |

### Write limits on Linux

With Landlock (Linux 5.19 or newer), commands can only write to the workspace, its git directory, temporary directories, package caches and the directories listed in `[confine] writable`. `sudo` does not work.

This does not limit reading or the network. An approved command can still read your keys and send them somewhere, or place code in `.git` or a package cache. On macOS, Windows and older kernels, writes are not limited. The start screen shows whether the limit is active.

### Other tools

- **`run_python`** has no network or process access. It can read workspace files that no rule denies, and is limited to 5 seconds and 256 MB.
- **WebAssembly** uses `wasmi`, which has an open advisory (RUSTSEC-2026-0482). Do not rely on it alone for hostile modules.
- **MCP servers** run as you, outside any sandbox. A project's `mcp_config.json` is ignored until you approve its exact contents. `--yes` does not approve it. MCP tools ask before each call unless the server marks them as read-only.

## Prompt injection

Files, command output and web pages can contain text meant to steer the model. The system prompt tells the model to ignore it, but that is no guarantee. For repositories you do not trust, use the Docker mode and keep approvals on. `AGENTS.md` and similar files are treated as instructions.

## Your data

- The configuration, chat logs and summaries are stored on your machine and only your user can read them (`0600`).
- Known credential formats are masked in logs. Unknown formats are not.
- Memory and facts are kept separate for each workspace, except facts marked as global.
- Tracing is off by default. When it is on, prompts, tool arguments and tool output are sent to Logfire, with known credential formats masked.

## Checks in CI

- Formatting, `clippy` without warnings, and tests on Linux, macOS and Windows
- `cargo audit` on every code change and every week. Exceptions are listed with a reason in `.cargo/audit.toml`.
- GitHub Actions from third parties are pinned to a commit.
- Releases are published only after all tests pass.

Changes that only touch Markdown files, `docs/` or the license skip the code checks.

## Reporting a vulnerability

Do not open a public issue. Use the [private reporting form](https://github.com/poornachandra24/Helix/security/advisories/new) and include a description, steps to reproduce the problem and its possible impact.
