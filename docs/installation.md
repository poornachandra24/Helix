# Installation

## macOS and Linux

```bash
curl -fsSL https://raw.githubusercontent.com/poornachandra24/Helix/main/install.sh | sh
```

The script installs the program to `~/.local/bin` and offers to start the setup.

- Linux needs x86_64 and glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36). On older systems use Docker. On ARM64, build from source.
- On Intel Macs, memory is searched by keyword only.

## Windows

```powershell
irm https://raw.githubusercontent.com/poornachandra24/Helix/main/install.ps1 | iex
```

The script installs the program to `$HOME\.helix\bin` and adds it to your user `PATH`. It does not need administrator rights.

## Docker

Only the mounted directory is visible in the container.

```bash
docker run -it --rm \
  --user "$(id -u):$(id -g)" \
  -v "$(pwd)":/workspace \
  -e HELIX_HOME=/workspace/.helix \
  ghcr.io/poornachandra24/helix:latest
```

In PowerShell:

```powershell
docker run -it --rm `
  -v "${PWD}:/workspace" `
  -e HELIX_HOME=/workspace/.helix `
  ghcr.io/poornachandra24/helix:latest
```

## Cargo

```bash
cargo install --locked --git https://github.com/poornachandra24/Helix
```

Do not run `cargo install helix`. That installs an unrelated project.

## Building from source

You need [Rust](https://rustup.rs/) 1.85 or newer. On Linux, also install OpenBLAS and gfortran:

```bash
sudo apt-get install -y libopenblas-dev gfortran    # Ubuntu, Debian
sudo dnf install -y openblas-devel gcc-gfortran     # Fedora
```

Then:

```bash
git clone https://github.com/poornachandra24/Helix.git
cd Helix
cargo build --release    # creates target/release/helix
```

## Setup

The first start opens the setup, which asks for a provider, its address, an API key and a model. Run `helix config` to change these settings later.

## Files

| System | Configuration | Memory and skills |
|---|---|---|
| Linux | `~/.config/helix/config.toml` | `~/.local/share/helix/` |
| macOS | `~/Library/Preferences/com.helix.helix/config.toml` | `~/Library/Application Support/com.helix.helix/` |
| Windows | `%APPDATA%\helix\helix\config\config.toml` | `%APPDATA%\helix\helix\data\` |

## Next steps

- [Security](security.md): what Helix can access
- [Skills](skills.md): instruction files for the model
- [Tracing](telemetry.md): sending traces to Logfire, off by default
