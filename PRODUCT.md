# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

*(Note: Terminal application targeting macOS, Linux, and Windows terminals — including Ghostty, Kitty, iTerm2, Windows Terminal, tmux/SSH, and macOS Terminal.app. Treated as an Operate-mode native terminal surface.)*

## Stack

delegated: Pure Rust (`rustc 1.100.1`, Edition 2024) — `clap 4.6.10` CLI, `ratatui 0.30.2` + `crossterm 0.29.0` + `frizbee 0.13.0` + `tui-input 0.15.6` TUI, `tokio 1.55.0` async runtime, `reqwest 0.13.5` (`rustls` + `ring`) with optional `wreq 0.16.5` TLS impersonation, `scraper 0.29.0`, `zip 9.10.0`, `sevenz-rust2 0.29.0`, `serde-saphyr 3.1.0` + `yaml-edit 0.3.6`, `quick-xml 0.43.0`, `rayon 1.12.0`.

## Users

Retro game archivists, emulator users, and handheld console owners who curate, verify, and sync personal ROM and BIOS libraries across many retro and modern platforms from the terminal (local desktop or headless SSH/tmux). *(Inferred from repository README, AGENTS.md, and user brief.)*

## Product Purpose

Find, browse, queue, download, verify, organize, and audit retro game ROMs and BIOS files across multiple configured archive sources in one keyboard-first, mouse-friendly terminal tool — without bundling game payloads or firmware. Success means instant startup, sub-millisecond search across 10k+ titles, reliable resumable multi-source transfers, trustworthy DAT hash verification, and lossless config/state preservation.

## Positioning

A single self-contained native binary that unifies multi-provider catalog discovery (HTTP archives, torrent/qBittorrent, and user-managed mirrors), No-Intro/Redump region & revision grouping, resumable `.part` downloads with DAT verification, comment-preserving YAML configuration, and additive SHA256-verified Android handheld transfers — faster and leaner than script/web-UI downloaders while preserving every library safety invariant.

## Operating Context

- Run via CLI subcommands (`init`, `consoles`, `download`, `bios`, `verify`, `report`, `tui`, `handheld inspect|transfer|audit`) or launched directly into the interactive TUI.
- Used locally on macOS/Linux/Windows terminals and remotely over SSH/tmux where GUI dialogs (such as `tkinter`) are unavailable.
- Operates over real, non-disposable user libraries (`ROMs/<console>/`, `BIOS/<console>/`, `.retrofetch-state.json`, `config.yml`, `overrides.yml`, `cache/wantlists/`).

## Capabilities and Constraints

- **Data compatibility**: Must read and write existing Retrofetch formats cleanly (`config.yml`, `overrides.yml`, `consoles.yml`, `cache/wantlists/<console>.json` schema v5, `roms_root/<console>/.retrofetch-state.json` schema v2, No-Intro/Redump XML DATs).
- **Transfer & safety contracts**:
  - `.part` files + validated HTTP `206 Partial Content` / `Content-Range` resume + atomic rename finalization; never silently restart resumable transfers destructively.
  - Strict path containment, regular-file/non-symlink verification, cross-platform filename sanitization, and non-colliding destinations.
  - Verification requires matching DAT data; missing/unusable DAT means `unverified`, never `verified`.
  - Archives kept by default; extraction and BIOS download are explicit opt-ins.
  - Ordered provider fallback; an acquired-but-unverified file is terminal and never refetched from another provider.
  - Cancellation stops retries/fallback immediately and persists remaining outcomes.
  - Torrent operations enforce exact file identity, validated staging paths, owned-job tags, loopback-only qBittorrent API, and credential redaction.
  - Comment-preserving writes to `config.yml` and `overrides.yml` via `yaml-edit`.
  - Bundled `consoles.yml`, templates, and `dats/` resolve cleanly regardless of working directory.
- **No bundled payloads or secrets**: Games, firmware, and credentials are never bundled or logged.

## Brand Commitments

- Name: **Retrofetch**.
- Voice: Direct, crisp, trustworthy operator copy — controls name their action, errors state problem and recovery, status labels never conflate "unverified" with "failed" or "verified".
- Visual overhaul authorized by the user brief (`/skill:impeccable you are free to overhaul the UI as well`).

## Evidence on Hand

- Reference Python codebase (`retrofetch/`), `consoles.yml` (150+ console entries), `dats/` stubs, `config.yml.example`, `overrides.yml.example`, `docs/handheld-setup.md`, and recorded CLI trycmd baselines in `rust/app-cases/`.

## Product Principles

1. **Instant response, zero blocking UI**: Every catalog load, fuzzy search, download, verification, and directory listing runs off the render thread; table rendering is strictly viewport-virtualized ($O(\text{rows visible})$).
2. **Honest status, zero silent failure**: Distinguish `verified`, `unverified` (no DAT / mismatch), `acquired`, `queued`, `downloading`, `failed`, and `cancelled` clearly across every screen.
3. **Keyboard-first, mouse-complete**: Full arrow + Vim (`j/k/h/l`) navigation, instant `/` filter, `Ctrl+K` omni-search, `Ctrl+P` command palette, plus accurate mouse click/scroll hit-testing.
4. **Safe over real libraries**: Atomic writes, verified resume, no-clobber destinations, and terminal-native directory browsing that works identically over SSH/tmux and desktop terminals.
5. **Restraint and density in Operate mode**: Every pixel serves scannability and throughput — no decorative chrome, no modal laziness, consistent visual vocabulary screen to screen.

## Accessibility & Inclusion

- High-contrast text and selection states across both 24-bit TrueColor terminals and 256-color / 16-color fallback terminals (`Terminal.app`, `NO_COLOR`, SSH).
- Semantic status always pairs text/glyph badges with color (never color alone).
- Full keyboard parity for every mouse action; no dependence on Kitty-only or `Ctrl+<digit>` chords that collide across terminal emulators.
