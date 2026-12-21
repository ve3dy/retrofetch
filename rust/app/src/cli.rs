//! Clap CLI definition matching all 11 Retrofetch commands and 34 flags.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// Keyboard-first retro game catalog, downloader, verifier, and handheld manager.
#[derive(Debug, Parser)]
#[command(
    name = "retrofetch",
    about = "Retro game catalog, downloader, verifier, and interactive TUI",
    after_help = "Run `retrofetch` with no subcommand in an interactive terminal to launch the TUI.",
    disable_version_flag = true,
    subcommand_required = false
)]
pub struct Cli {
    /// Show version
    #[arg(long = "version")]
    pub version: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create config.yml, overrides.yml, .env.example, and bootstrap dats/ layout.
    Init(InitArgs),

    /// List configured consoles, available sources, and local library counts.
    Consoles(ConsolesArgs),

    /// Download ROMs for one or all consoles.
    Download(DownloadArgs),

    /// Opt-in BIOS download to BIOS/{console}.
    Bios(BiosArgs),

    /// Rescan existing ROM files and update state with verification results.
    Verify(VerifyArgs),

    /// Generate a coverage report (markdown or json) from state files.
    Report(ReportArgs),

    /// Launch the interactive TUI command center.
    Tui(TuiArgs),

    /// Inspect and automatically install optional dependencies (qBittorrent, ADB, RAR) for full features.
    Setup(SetupArgs),

    /// Inspect Android handhelds, audit libraries, and safely add ROMs.
    Handheld(HandheldArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Overwrite existing files
    #[arg(long)]
    pub force: bool,

    /// Target directory for initialized files (defaults to current directory)
    #[arg(long = "dir")]
    pub directory: Option<PathBuf>,

    /// Target path for config.yml (places overrides.yml alongside it)
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ConsolesArgs {
    /// Filter by console type/class: A/cart (Cartridge), B/disc (Optical Disc), C/modern (Modern)
    #[arg(long = "class")]
    pub console_class: Option<String>,

    /// Include unsupported/out-of-scope classes (D, E, F)
    #[arg(long = "all")]
    pub show_all: bool,

    /// Path to config.yml
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Single console shortname (e.g. virtualboy). Omit to process all.
    #[arg(long = "console")]
    pub console: Option<String>,

    /// Max games per console (overrides config.default_limit)
    #[arg(long = "limit", allow_hyphen_values = true)]
    pub limit: Option<i64>,

    /// Print game list without downloading
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Skip qBittorrent/torrent sources for this run
    #[arg(long = "no-torrent")]
    pub no_torrent: bool,

    /// Print per-game event lines during download (uses event bus).
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Force refresh cached game catalogs instead of using cached wantlists.
    #[arg(long = "refresh", overrides_with = "no_refresh")]
    pub refresh: bool,

    /// Use cached game catalogs when available.
    #[arg(long = "no-refresh", overrides_with = "refresh", hide = true)]
    pub no_refresh: bool,

    /// Write coverage.md report after download completes.
    #[arg(long = "report", overrides_with = "no_report", hide = true)]
    pub report: bool,

    /// Do not write coverage.md report after download completes.
    #[arg(long = "no-report", overrides_with = "report")]
    pub no_report: bool,

    /// Extract downloaded archives for this run.
    #[arg(long = "extract", overrides_with = "no_extract")]
    pub extract: bool,

    /// Do not extract downloaded archives for this run.
    #[arg(long = "no-extract", overrides_with = "extract")]
    pub no_extract: bool,

    /// Path to config.yml
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

impl DownloadArgs {
    pub fn effective_refresh(&self) -> bool {
        self.refresh && !self.no_refresh
    }

    pub fn effective_write_report(&self) -> bool {
        !self.no_report
    }

    pub fn effective_extract(&self) -> Option<bool> {
        if self.extract {
            Some(true)
        } else if self.no_extract {
            Some(false)
        } else {
            None
        }
    }
}

#[derive(Debug, Args)]
pub struct BiosArgs {
    /// Console shortname (e.g. psx, ps2, saturn)
    #[arg(long = "console")]
    pub console: String,

    /// Limit BIOS files for a small probe run; default downloads all listed files.
    #[arg(long = "limit", allow_hyphen_values = true)]
    pub limit: Option<i64>,

    /// Preview BIOS files without downloading
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Path to config.yml
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Single console shortname
    #[arg(long = "console")]
    pub console: Option<String>,

    /// Path to config.yml
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ReportArgs {
    /// Path to config.yml
    #[arg(long = "config")]
    pub config: Option<PathBuf>,

    /// Output path (defaults to coverage.md for markdown; stdout for json unless set)
    #[arg(long = "output")]
    pub output: Option<PathBuf>,

    /// Output format: markdown or json
    #[arg(long = "format", default_value = "markdown")]
    pub format: String,

    /// Filter report to a single console shortname
    #[arg(long = "console")]
    pub console: Option<String>,
}

#[derive(Debug, Default, Args)]
pub struct TuiArgs {
    /// Path to config.yml
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Only inspect dependencies without installing anything (exits 1 if any are missing)
    #[arg(long = "check")]
    pub check: bool,

    /// Emit machine-readable JSON status report
    #[arg(long = "json")]
    pub json: bool,

    /// Install only a specific dependency (qbittorrent, rar, or adb)
    #[arg(long = "only")]
    pub only: Option<String>,

    /// Path to config.yml (used to check explicit qbittorrent_path if set)
    #[arg(long = "config")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct HandheldArgs {
    #[command(subcommand)]
    pub command: HandheldCommand,
}

#[derive(Debug, Subcommand)]
pub enum HandheldCommand {
    /// Read model, Android, display, shared-volume space and third-party package names.
    Inspect(HandheldInspectArgs),

    /// Plan additive size+SHA256 transfers; never overwrite or delete existing ROMs.
    Transfer(HandheldTransferArgs),

    /// Report library readiness as JSON (warnings alone do not fail).
    Audit(HandheldAuditArgs),
}

#[derive(Debug, Args)]
pub struct HandheldInspectArgs {
    /// Explicit authorized ADB device serial.
    #[arg(long = "serial", allow_hyphen_values = true)]
    pub serial: String,
}

#[derive(Debug, Args)]
pub struct HandheldTransferArgs {
    /// Source ROM library root directory.
    pub source: PathBuf,

    /// Shared /storage/VOLUME/ROMs destination, optionally a subdirectory.
    #[arg(long = "destination", allow_hyphen_values = true)]
    pub destination: String,

    /// Explicit authorized ADB device serial.
    #[arg(long = "serial", allow_hyphen_values = true)]
    pub serial: String,

    /// Minimum free GiB to preserve.
    #[arg(
        long = "headroom-gib",
        default_value_t = 5.0,
        allow_hyphen_values = true
    )]
    pub headroom_gib: f64,

    /// Copy verified additions; otherwise only plan.
    #[arg(long = "apply")]
    pub apply: bool,
}

#[derive(Debug, Args)]
pub struct HandheldAuditArgs {
    /// Source ROM library root directory.
    pub source: PathBuf,
}
