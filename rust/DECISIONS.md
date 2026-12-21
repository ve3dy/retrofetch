# Architectural Decisions (Retrofetch Rust Rewrite)

## ADR-001: Multi-crate Cargo Workspace inside `rust/`
Status: accepted (2026-12-21)
Context: Retrofetch spans pure core logic (config, catalog, ranker, state, DAT, archive extraction, reporting), network/source adapters (11 providers, host resolvers, resumable downloader, qBittorrent, handheld ADB), a rich interactive TUI, and a CLI binary. The `rust-anything` whole-app convention places the Rust port under `rust/` with the entry binary in `rust/app/`.
Decision: Organize `rust/` as a Cargo workspace (`edition = "2024"`, `rustc 1.100.1`) with four member crates:
- `rust/retrofetch-core` — pure config/YAML/catalog/ranker/cache/state/DAT/extractor/organizer/coverage/report/library_audit/events/resources
- `rust/retrofetch-sources` — HTTP/rate-limit/host-resolvers, all 11 source adapters, downloader, qBittorrent/torrent, dispatcher, orchestrator, handheld ADB
- `rust/retrofetch-tui` — overhauled Ratatui TUI
- `rust/app` — `retrofetch` CLI binary (clap) integrating all commands + TUI + trycmd app-case test harness
Consequences: Fast incremental builds, clear separation of pure deterministic logic vs. I/O vs. presentation, parallel subagent implementation by crate, and single standalone binary output.

## ADR-002: HTTP Transport (`reqwest 0.13.5` + `ring`) and Feature-Gated TLS Impersonation (`wreq 0.16.5`)
Status: accepted (2026-12-21)
Context: `reqwest 0.13` defaults to `aws-lc-rs`, requiring CMake/NASM/clang on Windows. Python uses `httpx` (4 adapters), `cloudscraper` (4 regex scrapers), and `curl_cffi` (`impersonate="chrome"`, 3 Switch/PS5/Xbox archive adapters). `rquest` is completely yanked on crates.io; `wreq 0.16.5` + `wreq-util 0.2.1` (`Profile::Chrome149`) is its maintained successor but compiles BoringSSL.
Decision: Use `reqwest 0.13.5` with `default-features = false`, `rustls-no-provider`, and `rustls 0.23.49` (`ring`) as the default HTTP/2 client everywhere (installing `rustls::crypto::ring::default_provider().install_default()` at startup). Put `wreq 0.16.5` + `wreq-util 0.2.1` behind an optional `impersonate` Cargo feature in `retrofetch-sources` so default builds stay pure/fast across all platforms while release/impersonate builds gain full BoringSSL Chrome TLS/H2 fingerprinting. Preserve strict HTTPS host allowlisting, cross-host `Authorization`/`Cookie` stripping on redirect, 4 MiB metadata body caps, and `HostRateLimiter` (`0.25s`/host, circuit breaker at 5× 403/429 for 60s).
Consequences: Zero CMake/NASM requirement for standard builds/tests; full browser TLS emulation available via `--features impersonate`.

## ADR-003: HTML Parsing with `scraper 0.29.0`
Status: accepted (2026-12-21)
Context: Python uses `selectolax.lexbor` and regex scrapers; Retrofetch uses comma-separated CSS selector groups (`.entry-content h4, .entry-content p` and `.cf-turnstile, .g-recaptcha, input[type=password]`) plus DOM parent/subtree traversal (`parent.css_first("span")`). `lol_html 3.0.3` lacks comma selector groups and DOM traversal; `tl` is unmaintained since Jan 2024.
Decision: Use `scraper 0.29.0` (`default-features = false, features = ["errors"]`) for all HTML parsing across all adapters (upgrading the legacy regex scrapers `romsfun`, `romsretro`, `coolrom`, `vimm` to structured parsing with exact behavioral parity).
Consequences: 1:1 CSS selector compatibility with `selectolax`, no unneeded CLI `getopts` dependency, faster and safer parsing than regexes.

## ADR-004: Archive Extraction (`zip 9.10.0`, `sevenz-rust2 0.29.0`, `tar`, External CLI RAR)
Status: accepted (2026-12-21)
Context: Retrofetch extracts `.zip`, `.7z`, `.tar*`, and `.rar` archives on opt-in. `zip 9.10.0` defaults to C `libzstd`; `sevenz-rust2 <= 0.21.0` had CVE-2026-61725 / RUSTSEC-2026-0245 zip-slip; `unrar`/`unrar-ng` crates vendor C++ UnRAR under the non-free UnRAR license.
Decision: Use `zip 9.10.0` (pure Rust `zstd-rs`, `deflate-flate2-zlib-rs`, `.enclosed_name()`, `.is_symlink()`, `.by_index_raw().crc32()`), `sevenz-rust2 0.29.0` (always resolving entries through `safe_join` + explicit symlink check + zip-bomb byte budget), pure Rust `tar` + `flate2`/`bzip2`/`xz2`, and external CLI (`unrar`/`unar`/`bsdtar`/`7z`) for `.rar` with `--` argument termination and post-extract path/symlink/size validation. All extraction runs inside `tokio::task::spawn_blocking`.
Consequences: Pure MIT/Apache-2.0 compatible licensing, full security against zip-slip and zip bombs, zero C++ toolchain requirement.

## ADR-005: Split YAML Architecture (`serde-saphyr 3.1.0` Read + `yaml-edit 0.3.6` Lossless Write)
Status: accepted (2026-12-21)
Context: Python uses `pydantic` for typed validation and `ruamel.yaml` for comment-preserving writes to `config.yml` and `overrides.yml`. `serde_yaml_ng` is stagnant, `serde_yml` is deprecated, and `serde-saphyr`'s `comments` feature does not preserve full file layout/header comments.
Decision: Parse and validate typed configs/consoles/overrides with `serde 1.0.230` + `serde-saphyr 3.1.0`; apply edits to user `config.yml`/`overrides.yml` through `yaml-edit 0.3.6` CST mutations followed by LF normalization + trailing newline + atomic write.
Consequences: User comments, blank lines, and ordering in `config.yml` and `overrides.yml` survive every TUI settings edit and queue save.

## ADR-006: Hashing & Streaming XML DAT Verification (`quick-xml 0.43.0`, `crc32fast`, `sha1`/`md-5` `0.11.0`, `rayon`)
Status: accepted (2026-12-21)
Context: DAT files can contain thousands of ROM entries, and local verification hashes large files. RustCrypto `digest 0.11` aligns with `zip 9.10.0` and `sevenz-rust2 0.29.0` and removed `LowerHex` from `Array`.
Decision: Parse No-Intro/Redump XML DATs via streaming `quick-xml 0.43.0`; hash with `crc32fast 1.5.6`, `sha1 0.11.0`, `md-5 0.11.0`, `sha2 0.11.0` (for handheld SHA256), formatted via `hex 0.4.3`; parallelize multi-file verification and library auditing across CPU cores with `rayon 1.12.0`.
Consequences: Single RustCrypto generation in `Cargo.lock`, fast streaming verification, zero quadratic memory blowup on large DATs.

## ADR-007: Native File Locking via `std::fs::File::lock` (Rust 1.89+)
Status: accepted (2026-12-21)
Context: `fs2` has been unmaintained since 2018; Rust 1.89 stabilized `std::fs::File::lock`, `lock_shared`, `try_lock`, and `unlock`.
Decision: Use `std::fs::File::lock` on dedicated `.lock` sidecar files alongside atomic temp+rename writes for wantlist cache and state persistence.
Consequences: Zero extra crate dependencies, safe cross-platform locking that never locks a target path being atomically replaced.

## ADR-008: Overhauled TUI Framework (`ratatui 0.30.2` + `crossterm 0.29.0` + `frizbee 0.13.0` + `tui-input 0.15.6`)
Status: accepted (2026-12-21)
Context: User requested migrating the Textual TUI to the best Rust TUI stack and overhauling UX/UI using Impeccable standards. Research (`rust/research/tui.md`) showed `ftui` has a non-OSI license rider, `cursive` pins conflicting `crossterm 0.28` and is stale, `iocraft` splits `unicode-width 0.1` and lacks Ratatui's widget ecosystem, and `ratatui 0.30.2` is the strongest cross-platform foundation.
Decision: Build `retrofetch-tui` on `ratatui 0.30.2` (`crossterm_0_29`, `layout-cache`, `macros`, `underline-color`), `crossterm 0.29.0` (`event-stream`), `frizbee 0.13.0` (MIT SIMD fuzzy search), `tui-input 0.15.6`, `unicode-width 0.2.3`, and `unicode-segmentation 1.14.0`. Implement manual viewport slicing for 10k+ row tables, `LayoutHitMap` mouse hit-testing, RAII terminal guard + panic hook, `KeyEventKind::Press` filtering, `Terminal.app` 256-color fallback, terminal-native `DirPicker`, `Ctrl+K` omni-search, `Ctrl+P` command palette, and live throughput `Sparkline` dashboard.
Consequences: Sub-millisecond frame times, single `crossterm 0.29` version, full keyboard + mouse ergonomics, zero dependency on `tkinter`.

## ADR-009: Embedded Bundled Data with Runtime Override Resolution
Status: accepted (2026-12-21)
Context: Retrofetch must run from any working directory without requiring the repo checkout on disk, while still allowing local `consoles.yml` and `dats/` overrides.
Decision: Embed `consoles.yml`, `config.yml.example`, `overrides.yml.example`, `.env.example`, and bundled `dats/no-intro/*.dat` directly into `retrofetch-core` using `include_str!`. Resolution order checks (1) explicit path / CWD override when present, (2) executable-adjacent data dir, (3) embedded fallback materialized or read directly in memory.
Consequences: True single-file standalone binary distribution across macOS, Linux, and Windows while preserving user-override flexibility.

## ADR-010: CLI Parity & Equivalence Bar
Status: accepted (2026-12-21)
Context: Existing users and scripts rely on Retrofetch CLI commands, flags, exit codes (`0`, `1`, `2`, `130`), JSON schemas (`report --format json`, `handheld inspect|transfer|audit`), Markdown report format, and on-disk state/cache compatibility.
Decision: Match all 11 CLI commands, 34 flags, exit codes, on-disk schemas (state v2, wantlist cache v5, config/overrides YAML), JSON output schemas, and Markdown output format. Compare error messages on non-zero exits with `--stderr status-only` where clap usage formatting differs from Typer, while keeping exact semantic error messages and exit codes. Normalize timestamps in recorded CLI cases.
Consequences: Seamless drop-in migration and bidirectional state/config compatibility with Python Retrofetch (`app handoff`).

## ADR-011: Isolated Deterministic Testing & Non-Disposable User Data
Status: accepted (2026-12-21)
Context: Local `ROMs/`, `BIOS/`, `cache/`, `.cache/`, `config.yml`, and `retrofetch.log` hold real user libraries and ongoing work; live network scraping/downloading must never run during automated verification.
Decision: Keep all unit, integration, trycmd (`rust/app-cases/`), PTY TUI, and benchmark tests strictly isolated in temporary directories with synthetic fixtures and local loopback HTTP mock servers (`tokio::net::TcpListener`). Never copy local user `config.yml` into recorded cases.
Consequences: 100% deterministic, offline-safe, fast test suite with zero risk to user data.
