# Versioning, Shipping, and Contribution Guide

This document outlines the release versioning rules, how releases are published, and how to contribute.

---

## 1. Semantic Versioning Policy

Helix follows [Semantic Versioning 2.0.0](https://semver.org/). Version numbers follow the `MAJOR.MINOR.PATCH` format:

*   **MAJOR** version increments denote incompatible API changes:
    *   Breaking changes to the `Tool` trait or the core `SandboxBackend` interfaces.
    *   Breaking modifications to the SQLite database schema without automatic backward-compatible migrations.
    *   Major refactoring of the configuration layout (`config.toml`) that renders older configurations invalid.
*   **MINOR** version increments add backward-compatible functionality:
    *   Adding new commands (e.g., `/thinking`) or new options to `/config`.
    *   Introducing new built-in tools or sandbox backends.
    *   Extending the metrics engine, semantic memory or the eval suite in `evals/`.
*   **PATCH** version increments introduce backward-compatible bug fixes:
    *   Resolving terminal display bugs, edge cases in token estimation, or path validation errors.
    *   Security patches or dependency updates.

---

## 2. Shipping & Publication Pipeline

Helix is distributed as source code, binaries and a Docker image:

### 2.1 Source
Helix is **not** on crates.io. The crate named `helix` there is an unrelated project.

### 2.2 Precompiled Binaries (GitHub Releases)
GitHub Actions builds these for every release:
*   **Linux**: `x86_64-unknown-linux-gnu`, needs glibc 2.35 or newer.
*   **macOS**: separate binaries for Apple Silicon (`aarch64-apple-darwin`) and Intel (`x86_64-apple-darwin`).
*   **Windows**: `x86_64-pc-windows-msvc`.

### 2.3 Pre-built Docker Images
Docker images are built and pushed to the GitHub Container Registry (`ghcr.io/poornachandra24/helix`):
*   Includes a pre-configured environment with Rust, Node.js, and Python runtimes so the agent can execute code immediately without installing dependencies on the host.

---

## 3. Getting Started for New Users

### Installation
Users can install Helix using one of the following standard methods:

**macOS & Linux (Shell Script)**
Downloads the correct precompiled binary, extracts it, installs it to `~/.local/bin`, and offers to configure/launch Helix:
```bash
curl -fsSL https://raw.githubusercontent.com/poornachandra24/Helix/main/install.sh | sh
```

**Windows (PowerShell)**
Downloads the native MSVC executable, installs it to `~/.helix/bin`, updates the user `PATH` environment variable, and offers to configure/launch Helix:
```powershell
irm https://raw.githubusercontent.com/poornachandra24/Helix/main/install.ps1 | iex
```

**Via Cargo (Rust developers)**
```bash
cargo install --git https://github.com/poornachandra24/Helix helix
```
Do not run `cargo install helix`; that installs an unrelated project.

### Initial Configuration
On first execution (or by running `helix config`), Helix launches an interactive command-line setup wizard to configure your preferred LLM provider, API base URL, API keys, and model selections.

The wizard writes `config.toml`; see the [Installation Guide](installation.md) for its location on each system.

To run the interactive CLI chat session, invoke:
```bash
helix
```

---

## 4. Contributing Guide for Developers

We welcome contributions from the community! Follow these steps to set up, test, and submit changes.

### 4.1 Development Setup
1.  Clone the repository:
    ```bash
    git clone https://github.com/poornachandra24/helix.git
    cd helix
    ```
2.  Install dependencies: A current stable Rust toolchain (1.85 or newer).

### 4.2 Code Style & Quality Checklists
All pull requests must pass the following sanity checks:

*   **Formatting**: Format code according to rustfmt guidelines:
    ```bash
    cargo fmt --all -- --check
    ```
*   **Linting**: Ensure code conforms to Clippy compiler lints (no warnings allowed):
    ```bash
    cargo clippy --all-targets -- -D warnings
    ```
*   **Testing**: Ensure the entire test suite passes successfully:
    ```bash
    cargo test --all-targets
    ```

### 4.3 Pull Request Lifecycle
1.  **Fork & Branch**: Create a descriptive branch name (e.g., `feature/async-stdin` or `fix/path-traversal`).
2.  **Changelog**: Add a brief entry in `CHANGELOG.md` under the `[Unreleased]` section.
3.  **Submit**: Open a Pull Request targeting the `main` branch. Ensure the automated CI checks (format, clippy, unit tests) pass before requesting a review.
