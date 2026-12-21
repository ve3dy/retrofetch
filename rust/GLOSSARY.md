# Retrofetch Rust Glossary

Canonical mapping of Python domain concepts to Rust crates, modules, and types. Every crate and worker MUST use these exact names.

| Domain Concept | Python Origin | Rust Crate / Module | Rust Symbol |
| --- | --- | --- | --- |
| Application Config | `retrofetch/config.py:Config` | `retrofetch_core::config` | `Config`, `TorrentMode` |
| Console Metadata Entry | `consoles.yml` dict | `retrofetch_core::config` | `ConsoleEntry`, `ConsolesFile` |
| Per-Console Override | `retrofetch/config.py:ConsoleOverride` | `retrofetch_core::config` | `ConsoleOverride`, `OverridesMap` |
| Config Error | `retrofetch/config.py:ConfigError` | `retrofetch_core::config` | `ConfigError` |
| Atomic File Write | `retrofetch/_fs.py:atomic_write_text` | `retrofetch_core::fs_util` | `atomic_write_text`, `atomic_write_bytes` |
| Filename Sanitization | `retrofetch/sanitize.py:sanitize_filename` | `retrofetch_core::sanitize` | `sanitize_filename` |
| Bundled Resources | `retrofetch/_resources.py` | `retrofetch_core::resources` | `BundledResource`, `read_bundled_text`, `find_data_file` |
| Catalog Schema Version | `retrofetch/catalog.py:CATALOG_SCHEMA_VERSION` | `retrofetch_core::catalog` | `CATALOG_SCHEMA_VERSION: u32 = 5` |
| Parsed No-Intro/Redump Name | `retrofetch/catalog.py:ParsedName` | `retrofetch_core::catalog` | `ParsedName`, `parse_nointro_name` |
| Catalog File / Entry | `retrofetch/catalog.py:CatalogFile, CatalogEntry` | `retrofetch_core::catalog` | `CatalogFile`, `CatalogEntry` |
| Title Normalization | `retrofetch/catalog.py:_normalize_title` | `retrofetch_core::catalog` | `normalize_title`, `title_key`, `revision_score` |
| Wantlist Resolution | `retrofetch/ranker.py:resolve_download_set` | `retrofetch_core::ranker` | `resolve_download_set` |
| Cached Wantlist | `retrofetch/wantlist_cache.py:CachedWantlist` | `retrofetch_core::wantlist_cache` | `CachedWantlist`, `WantlistCache` |
| Persistent State | `retrofetch/state.py:State, GameEntry, GameAttempt` | `retrofetch_core::state` | `STATE_VERSION = 2`, `State`, `GameEntry`, `GameAttempt`, `GameStatus`, `TerminalOutcome`, `TransferPhase`, `VerificationStatus` |
| DAT Verification | `retrofetch/dat.py:RomEntry, DatIndex, VerifyResult` | `retrofetch_core::dat` | `RomEntry`, `DatIndex`, `VerifyResult`, `load_dat_index`, `verify_file`, `verify_zip_member` |
| DAT Lookup & Bootstrap | `retrofetch/dat_fetch.py` | `retrofetch_core::dat_fetch` | `find_dat_for_console`, `bootstrap_dats` |
| Archive Extraction | `retrofetch/extractor.py` | `retrofetch_core::extractor` | `ExtractionError`, `extract_archive` |
| Output Organizer | `retrofetch/organizer.py` | `retrofetch_core::organizer` | `unique_destination`, `organize_extracted` |
| Coverage & Reports | `retrofetch/coverage.py`, `retrofetch/report.py` | `retrofetch_core::coverage`, `retrofetch_core::report` | `ConsoleCoverage`, `CoverageReport`, `compute_coverage`, `filter_coverage_report`, `write_coverage_markdown`, `write_coverage_json` |
| Library Audit | `retrofetch/library_audit.py` | `retrofetch_core::library_audit` | `AuditIssue`, `AuditReport`, `collect_library_files`, `audit_library` |
| Event Bus | `retrofetch/events.py` | `retrofetch_core::events` | `DownloadEvent`, `EventBus` |
| HTTP Client & Rate Limiter | `retrofetch/http.py` | `retrofetch_sources::http` | `HttpClient`, `HostRateLimiter` |
| Source Contracts & Registry | `retrofetch/sources/__init__.py`, `registry.py` | `retrofetch_sources::types`, `registry` | `SourceError`, `DownloadCandidate`, `Transport`, `SourceAdapter`, `SourceSpec`, `SOURCE_SPECS`, `available_sources` |
| Host Resolvers | `retrofetch/sources/_host_resolvers.py` | `retrofetch_sources::host_resolvers` | `ResolvedLink`, `resolve_buzzheavier`, `resolve_mediafire`, `resolve_buffdrive`, `resolve_filekeeper` |
| Source Adapters (11) | `retrofetch/sources/*.py` | `retrofetch_sources::adapters::*` | `MinervaHttpSource`, `MinervaTorrentSource`, `ArchiveOrgSource`, `RomsfunSource`, `RomsretroSource`, `CoolromSource`, `VimmSource`, `RomsimSource`, `RomslabSource`, `TelegramChannelSource`, `BiosSource` |
| Resumable HTTP Downloader | `retrofetch/downloader.py` | `retrofetch_sources::downloader` | `DownloadProgress`, `DownloadOptions`, `download_file` |
| qBittorrent & Torrent Staging | `retrofetch/qbittorrent.py`, `torrent.py` | `retrofetch_sources::qbittorrent`, `torrent` | `QBittorrentClient`, `TorrentSession`, `stage_and_finalize_torrent` |
| Provider Fallback & Orchestration | `retrofetch/dispatcher.py`, `orchestrator.py` | `retrofetch_sources::dispatcher`, `orchestrator` | `DispatchResult`, `RunReport`, `run_console` |
| Android Handheld ADB | `retrofetch/handheld.py` | `retrofetch_sources::handheld` | `HandheldError`, `AdbClient`, `inspect_device`, `transfer_library` |
| Overhauled TUI App | `retrofetch/tui/app.py` | `retrofetch_tui::app` | `RetrofetchTui`, `ScreenId`, `ModalId`, `Theme`, `LayoutHitMap` |
| CLI Entrypoint | `retrofetch/cli.py` | `retrofetch` (`rust/app/src/main.rs`) | `Cli`, `Commands`, `HandheldCommands` |
