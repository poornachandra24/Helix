# Contributing

## Setup

See [Building from source](installation.md#building-from-source). Keep the checkout outside `/tmp`: commands may write there, so the tests of the write limits would fail.

## Before you open a pull request

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
```

1. Create a branch such as `feat/short-name` or `fix/short-name`.
2. Use [Conventional Commits](https://www.conventionalcommits.org/) for commit messages, such as `fix: handle empty files`.
3. Open a pull request to `main`. The check `CI Succeeded` must pass.

## Tests

| Where | What | Command |
|---|---|---|
| `src/**` | Unit tests | `cargo test --lib` |
| `tests/e2e/main.rs` | The real program against a scripted model: consent, containment, worktrees, swarm, verification, privacy | `cargo test --test e2e` |
| `tests/e2e/terminal.rs` | The interactive terminal through a pseudo-terminal (Linux and macOS) | `cargo test --test e2e terminal` |
| Ignored tests | The Docker sandbox and the real embedding model (128 MB download) | `cargo test -- --ignored` |
| `scripts/test_check_docs_only.sh` | The script that lets documentation changes skip CI | run it directly |
| `evals/` | Coding tasks with a real model, by hand | see [evals/README.md](../evals/README.md) |

The checkout and its `target` directory must not be below `/tmp`, because commands may write there and the tests of write confinement would fail. `HELIX_TEST_BIN=/path/to/helix` runs the end-to-end tests against another program, such as a downloaded release.

## Versions

Helix follows [Semantic Versioning](https://semver.org/):

- **Major**: changes that break the `Tool` or `SandboxBackend` interfaces, the database or `config.toml`
- **Minor**: new commands, tools and options
- **Patch**: bug fixes, security fixes and dependency updates

## Releases

1. Release Please keeps a pull request open that raises the version and updates `CHANGELOG.md`. That section becomes the release notes, so edit it there before merging.
2. After the merge, the release is hidden as a draft. CI runs again and builds and tests the programs and the Docker image.
3. If everything passes, the image and the release are published.

Each release has programs for Linux (x86_64), macOS (Apple Silicon and Intel) and Windows (x86_64), and a Docker image with Rust, Node.js and Python. Helix is not on crates.io; the crate named `helix` is an unrelated project.
