# Helix Deployment Guide

How to run the commands of a Helix session locally, in a Docker container, or as WebAssembly (Wasm) modules.

---

## 1. Local Execution & Development

Commands run directly on your machine. This is the fastest mode and the least protected one.

### Prerequisites
*   A current stable Rust toolchain (edition 2024 needs 1.85 or newer), only to build from source
*   Docker (optional, for sandboxed mode)
*   On Linux, `libopenblas-dev` and `gfortran` to build from source

### Building the Binary
```bash
cargo build --release
```
The compiled executable is created at `target/release/helix`.

### Session & Configuration Files
Helix configures itself in your home directory under the following locations:
*   **Config File**: `~/.config/helix/config.toml` on Linux (contains API keys, active provider, model selections, and thinking levels; maps to `~/Library/Preferences/com.helix.helix/config.toml` on macOS).
*   **Vector Database**: `~/.local/share/helix/` on Linux (contains SQLite `memory_meta.db` and `memory_index.tvim`; maps to `~/Library/Application Support/com.helix.helix/` on macOS).
*   **Active Skills**: `~/.local/share/helix/skills/` on Linux (Markdown extension skills; maps to `~/Library/Application Support/com.helix.helix/skills/` on macOS).

---

## 2. Docker Sandbox

This mode gives the strongest protection Helix offers: commands see only the workspace. They can still change everything in it and use the network.

### 2.1 Activation
In the REPL, switch sandbox modes:
```
[Ctx: 1.0%] > /config
(Select Sandbox Mode -> Docker)
```
Or edit your `~/.config/helix/config.toml`:
```toml
sandbox_mode = "docker"
```

### 2.2 Daemon Container Setup
When sandboxing is set to `Docker`, Helix launches a background container (`rust:latest`) on startup:
*   **Workspace Mapping**: Mapped from the host's current directory to `/workspace` inside the container.
*   **Mounts**: Only the workspace is mounted. Downloaded dependencies stay inside the container until it is removed.
*   **User Ownership**: Maps container operations to the host's exact UID/GID to avoid writing root-owned files to the host.

### 2.3 Resource Boundaries
The container is started with limits on memory and CPU, roughly like this:
```bash
docker run -d --rm \
  --memory 512m \
  --cpus 1.0 \
  -v $CWD:/workspace \
  rust:latest cat
```

---

## 3. WebAssembly (Wasm) Execution

In **Wasm mode** there is no shell. The model can only run WebAssembly modules that are already compiled. `wasmi` has an open security advisory, so do not rely on this mode alone against hostile modules (see [security.md](security.md)).

### 3.1 Execution Engine (`wasmi`)
Helix uses the `wasmi` interpreter to execute compiled WebAssembly modules locally:
1.  **Jail Directory**: Restricts Wasm operations to a localized `wasm_jail/` folder.
2.  **WASI and Fuel**: Modules get the clock, standard input and output and the jail directory through WASI. A fuel limit stops endless loops.

### 3.2 Running a Module
Use the `wasm_execute` tool by placing your compiled WebAssembly file (`.wasm`) in the workspace:
*   Helix loads the binary bytes into `wasmi::Module`.
*   Looks for an entrypoint function (`_start`, `main`, or exported routines).
*   Runs the code to completion and returns the execution status.
