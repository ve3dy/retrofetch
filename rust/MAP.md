# Retrofetch Whole-App Rust Port Map

## Goal
Rewrite Retrofetch from Python (Typer/Rich/Textual) to a standalone, significantly faster, user-friendly pure Rust application (`rust/`) with full CLI/data-format parity, all 11 source adapters, and an overhauled Operate-mode Ratatui TUI (`DESIGN.md`). Keep the original Python implementation intact as reference.

## Decisions & References
- Architectural Decisions: [rust/DECISIONS.md](DECISIONS.md) (ADR-001 through ADR-011)
- Domain Glossary: [rust/GLOSSARY.md](GLOSSARY.md)
- Crate Research: [rust/research/dependencies.md](research/dependencies.md), [rust/research/tui.md](research/tui.md)
- Product & Design: [PRODUCT.md](../PRODUCT.md), [DESIGN.md](../DESIGN.md)
- Recorded CLI Cases: [rust/app-cases/](app-cases/)

## Wave Plan & Unit Status

| Wave | Crate / Unit | Scope | Paths | Status |
| --- | --- | --- | --- | --- |
| 0 | Discovery, Research & CLI Baseline | Crate research, `app record`, `front-door`, ADRs, Glossary, Product & Design | `rust/research/`, `rust/app-cases/`, `rust/DECISIONS.md`, `PRODUCT.md`, `DESIGN.md` | done |
| 1 | `retrofetch-core` (Foundation) | `fs_util`, `sanitize`, `resources`, `config` (+ `yaml-edit`), `catalog`, `ranker`, `wantlist_cache`, `state`, `events` | `rust/retrofetch-core/src/` | done |
| 1b | `retrofetch-core` (Verify & Reports) | `dat`, `dat_fetch`, `extractor`, `organizer`, `coverage`, `report`, `library_audit` | `rust/retrofetch-core/src/` | done |
| 2 | `retrofetch-sources` (Providers) | `http` (+ `HostRateLimiter` + optional `wreq`), `types`, `registry`, `host_resolvers`, all 11 source adapters | `rust/retrofetch-sources/src/` | done |
| 2b | `retrofetch-sources` (Execution) | `downloader`, `qbittorrent`, `torrent`, `dispatcher`, `orchestrator`, `handheld` | `rust/retrofetch-sources/src/` | done |
| 3 | `retrofetch-tui` (Overhauled UI) | Ratatui 0.30.2 + Crossterm 0.29 + Frizbee + tui-input: all 12 screens/modals, virtualized tables, sparkline dashboard, native DirPicker, Ctrl+K omni-search, Ctrl+P palette, mouse hit-testing | `rust/retrofetch-tui/src/` | done |
| 4 | `rust/app` (CLI Integration & Pure Binary) | Wire all 11 CLI commands & 34 flags into `rust/app`, trycmd tests, Windows double-click TUI entry, 0% Python fallback | `rust/app/src/`, `rust/app/tests/` | done |
| 5 | Verification, PTY E2E & Benchmarks | `cargo test`, `clippy -D warnings`, `rustfmt`, `app replay` (39/39), cross-format handoff, real PTY TUI verification across all screens, Rust vs Python benchmarks, `obligations --check` | `rust/` | done |

## Out of Scope / Non-Goals
- Bundling game ROMs, BIOS firmware, or credentials.
- Modifying user's local `ROMs/`, `BIOS/`, `cache/`, `.cache/`, or `config.yml`.
- Deleting the Python reference implementation before explicit user cutover approval.
- Waiving or attesting `rust-anything` obligations without explicit user item-by-item approval.
