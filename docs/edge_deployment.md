# Deployment

Commands can run on your machine, in a Docker container or as WebAssembly modules. Set the mode with `/config` or in `config.toml`:

```toml
sandbox_mode = "docker"   # local, worktree, docker or wasm
```

See [Security](security.md) for what each mode protects.

## Local

Commands run directly on your machine. This is the default, the fastest mode and the least protected one.

## Worktree

Commands run in a copy of your git repository, and the changes are merged back afterwards. See [Architecture](architecture.md#worktree).

## Docker

Helix starts a `rust:latest` container in the background, roughly like this:

```bash
docker run -d --rm \
  --memory 512m \
  --cpus 1.0 \
  -v $CWD:/workspace \
  rust:latest cat
```

- Only the workspace is mounted, as `/workspace`. Commands can change everything in it and use the network.
- Downloaded packages are deleted together with the container.
- Files are created with your user and group ID.

## WebAssembly

There is no shell in this mode. The model can only run compiled `.wasm` files from the workspace, with the `wasm_execute` tool.

- Modules run in the `wasmi` interpreter and can only access the `wasm_jail/` directory.
- Helix calls `_start`, `main` or another exported function.
- A fuel limit stops endless loops.

`wasmi` has an open security advisory, so do not rely on this mode alone for hostile modules.

## Files

| Contents | Linux | macOS |
|---|---|---|
| Configuration and API keys | `~/.config/helix/config.toml` | `~/Library/Preferences/com.helix.helix/config.toml` |
| Memory | `~/.local/share/helix/` | `~/Library/Application Support/com.helix.helix/` |
| Skills | `~/.local/share/helix/skills/` | `~/Library/Application Support/com.helix.helix/skills/` |
