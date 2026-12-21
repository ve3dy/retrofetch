<h1 align="center">
  <img src="docs/assets/readme-banner.png" alt="Retrofetch: Build your retro vault from the terminal" width="100%">
</h1>

<p align="center">
  <a href="https://github.com/ve3dy/retrofetch/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/ve3dy/retrofetch/ci.yml?branch=master&style=flat-square&label=CI&labelColor=1C1933" alt="CI status"></a>
  <a href="https://github.com/ve3dy/retrofetch/releases/latest"><img src="https://img.shields.io/github/v/release/ve3dy/retrofetch?style=flat-square&label=Release&color=4C35F0" alt="Latest release"></a>
  <a href="https://github.com/ve3dy/retrofetch"><img src="https://img.shields.io/github/languages/top/ve3dy/retrofetch?style=flat-square&color=1C1933" alt="Top language"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-1C1933?style=flat-square" alt="Platforms">
  <a href="LICENSE"><img src="https://img.shields.io/github/license/ve3dy/retrofetch?style=flat-square&color=4C35F0" alt="MIT License"></a>
</p>

<p align="center">
  <a href="#install"><b>Install</b></a>
  &nbsp;&middot;&nbsp;
  <a href="#preview">Preview</a>
  &nbsp;&middot;&nbsp;
  <a href="#quick-start">Quick start</a>
  &nbsp;&middot;&nbsp;
  <a href="#features">Features</a>
  &nbsp;&middot;&nbsp;
  <a href="#keyboard-shortcuts">Shortcuts</a>
  &nbsp;&middot;&nbsp;
  <a href="#cli">CLI</a>
  &nbsp;&middot;&nbsp;
  <a href="#configuration">Config</a>
</p>

<p align="center">
  Browse, queue, download, verify, and organize retro game libraries across 93 consoles from one fast native terminal app.
</p>

## Preview

<p align="center">
  <img src="docs/assets/tui-home.png" alt="Retrofetch TUI console browser and live preview pane" width="100%">
</p>

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/assets/tui-browser.png" alt="Retrofetch SNES catalog browser with queued titles" width="100%"><br>
      <sub><b>Catalog browser</b>: fuzzy filter, sort, and queue titles with <code>Space</code></sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/assets/tui-search.png" alt="Retrofetch Ctrl+K omni-search across consoles" width="100%"><br>
      <sub><b>Omni-search (<code>Ctrl+K</code>)</b>: search across every loaded console at once</sub>
    </td>
  </tr>
</table>

## Install

Downloads the latest prebuilt binary from [GitHub Releases](https://github.com/ve3dy/retrofetch/releases/latest), verifies its SHA-256 checksum, and installs `retrofetch` to your user bin directory.

**macOS & Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/ve3dy/retrofetch/master/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/ve3dy/retrofetch/master/install.ps1 | iex
```

<details>
<summary>Installer options, manual downloads, and uninstall</summary>

- **Pin a version**: set `RETROFETCH_VERSION=v0.2.0` before running either installer.
- **Custom location**: set `RETROFETCH_HOME` / `RETROFETCH_BIN_DIR` (macOS/Linux) or `RETROFETCH_INSTALL_DIR` (Windows).
- **Uninstall**:
  - macOS & Linux: `curl -fsSL https://raw.githubusercontent.com/ve3dy/retrofetch/master/install.sh | sh -s -- --uninstall`
  - Windows: `& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ve3dy/retrofetch/master/install.ps1))) -Uninstall`
- **Manual archives**: grab the `.tar.gz` or `.zip` directly from [GitHub Releases](https://github.com/ve3dy/retrofetch/releases/latest) (verified against `SHA256SUMS.txt`).

</details>

## Quick start

Launch the interactive TUI with:

```sh
retrofetch
```

1. **First run.** Configure your `ROMs/` and `BIOS/` folders directly inside the terminal setup wizard (works locally and over SSH/tmux).
2. **Browse & filter.** Filter consoles by media type (`c`: **Cartridge**, **Disc**, **Modern**) or list status (`l`), press `/` to fuzzy-search, or hit `Ctrl+K` to search games across all consoles at once.
3. **Queue.** Press `Space` to queue games (`Ctrl+A` / `Ctrl+U` to queue or clear all matches).
4. **Download.** Press `Enter` to review the queue and start transfers. `Esc` returns to browsing while downloads continue in the background; `F6` or `d` brings back the live transfer dashboard.

## Features

- **Native Rust TUI & CLI (`ratatui` + `clap`)**: Instant startup, sub-millisecond fuzzy search (`frizbee`), viewport-virtualized tables over 10k+ titles, full keyboard + mouse support, and TrueColor / 256-color / 16-color terminal adaptation.
- **Always-fresh catalogs (Stale-While-Revalidate)**: Cached game lists render immediately on launch while unloaded consoles and caches older than 10 minutes refresh quietly in the background (with per-host rate limiting, circuit breaking, and transient-error preservation).
- **Ordered multi-provider fallback**: Routes Cartridge, Disc, and Modern tiers across configured HTTP archives, mirrors, and optional local qBittorrent torrent transfers.
- **Safe, resumable transfers**: HTTP downloads write to `.part` files with validated `Range` (`206 Partial Content`) resume and atomic finalization. Local files are never clobbered.
- **Honest DAT verification**: Verifies ROMs by CRC32, SHA-1, and MD5 against No-Intro and Redump XML DATs. Missing or unusable DATs are marked **Unverified**, never reported as verified. Archives are kept by default; extraction and BIOS downloads are explicit opt-ins.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `/` | Fuzzy-filter consoles or games |
| `Ctrl+K` | Omni-search across all cached game lists |
| `Ctrl+P` | Open the command palette |
| `c` / `l` | Cycle console **Type** (`Cartridge` / `Disc` / `Modern`) or **List** filter |
| `Space` | Queue or unqueue the highlighted game |
| `Ctrl+A` / `Ctrl+U` | Queue or clear all matching games |
| `r` / `R` | Refresh highlighted console / force-refresh all game lists |
| `Enter` | Open console, review queue, or confirm action |
| `F6` / `d` | Open live transfers dashboard |
| `b` / `h` / `C` | Open BIOS manager, Library History, or Coverage dashboard |
| `,` / `D` | Open Settings editor or Dependency Setup (`qBittorrent`, `ADB`, `RAR`) |
| `Esc` / `?` / `q` | Go back / contextual help / quit safely |

## CLI

Every major workflow is also scriptable from the command line:

```bash
retrofetch init                                  # Create config.yml, overrides.yml, and dats/
retrofetch consoles --class cartridge            # List consoles (aliases: cartridge|disc|modern or A|B|C)
retrofetch download snes --limit 25              # Download top ranked titles for a console
retrofetch bios psx                              # Opt-in BIOS download into BIOS/<console>
retrofetch verify --all                          # Rescan local ROMs against DAT files
retrofetch report --format markdown              # Export library coverage report
retrofetch setup                                 # Inspect / install optional dependencies
```

## Configuration

Retrofetch reads `config.yml`, `overrides.yml`, and `consoles.yml`, keeping comments intact when saving from the TUI Settings screen (`,`). Start from [config.yml.example](config.yml.example), [overrides.yml.example](overrides.yml.example), and [.env.example](.env.example).

- Library state persists per console at `roms_root/<console>/.retrofetch-state.json`.
- Wantlist caches live under `cache/wantlists/` (set `RETROFETCH_NO_AUTO_SYNC=1` to disable launch background sync).
- Torrent downloads integrate only with a loopback-bound local qBittorrent instance and never touch unrelated jobs.

## Build from source

Requires **Rust 1.93+** (Edition 2024).

```bash
# Release binary with Chrome TLS impersonation (recommended)
cargo build --manifest-path rust/Cargo.toml --release --bin retrofetch --features retrofetch-sources/impersonate

# Standard release binary (rustls only)
cargo build --manifest-path rust/Cargo.toml --release --bin retrofetch

# Quality gates
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace -q
```

<details>
<summary>Legacy Python reference implementation (Python 3.10 to 3.13)</summary>

The repository also retains the original Python CLI/TUI reference under `retrofetch/`:

```bash
python -m venv .venv
. .venv/bin/activate   # Windows PowerShell: .\.venv\Scripts\Activate.ps1
python -m pip install -e . pytest ruff==0.16.6 pyright
python -m retrofetch --help
python -m pytest -q && python -m ruff check . && pyright
```

</details>

## Repositories & legal notice

Retrofetch is mirrored on both [GitHub](https://github.com/ve3dy/retrofetch) and [GitLab](https://gitlab.com/ve3dy/retrofetch).

Retrofetch prepares and verifies your library; it is not an emulator. Games and firmware are not bundled. Use authorized content and respect provider terms.

## License

[MIT](LICENSE) &copy; 2026 Ve3dy

---

<p align="center">
  <sub>Setting up an Android retro handheld? See the optional <a href="docs/handheld-setup.md">Android handheld setup guide</a>.</sub>
</p>
