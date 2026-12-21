//! CLI logging setup, verbose event formatter, and live `indicatif` progress display.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::{Arc, Mutex};

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use retrofetch_core::events::DownloadEvent;
use tokio::sync::broadcast;
use tracing_subscriber::EnvFilter;

/// Initialize structured file logging to `log_file` (without writing noise to stdout).
pub fn setup_logging(log_file: &Path) {
    if let Some(parent) = log_file.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let Ok(file) = OpenOptions::new().create(true).append(true).open(log_file) else {
        return;
    };
    let writer = Mutex::new(file);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
}

/// Format a [`DownloadEvent`] as a single verbose CLI line matching Python's `verbose_formatter`.
pub fn format_verbose_event(event: &DownloadEvent) -> Option<String> {
    match event {
        DownloadEvent::GameStart { game, source, .. } => {
            Some(format!("-> Starting {game} from {source}"))
        }
        DownloadEvent::GameStage {
            game,
            stage,
            detail,
            ..
        } => {
            let suffix = detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            Some(format!("... {game}: {stage}{suffix}"))
        }
        DownloadEvent::GameDone {
            game, size, sha1, ..
        } => {
            let sha1_str = sha1
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!("{}...", &s[..s.len().min(8)]))
                .unwrap_or_else(|| "sha1=?".to_string());
            Some(format!("[OK] Acquired {game} ({size} bytes, {sha1_str})"))
        }
        DownloadEvent::GameUnverified {
            game,
            source,
            reason,
            ..
        } => {
            let suffix = reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            Some(format!("[?] Unverified {game} from {source}{suffix}"))
        }
        DownloadEvent::GameSkipped { game, reason, .. } => Some(format!("[SKIP] {game}: {reason}")),
        DownloadEvent::GameCancelled { game, reason, .. } => {
            let suffix = reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            Some(format!("[CANCEL] {game}{suffix}"))
        }
        DownloadEvent::GameFailed { game, reason, .. } => {
            Some(format!("[X] Failed {game}: {reason}"))
        }
        DownloadEvent::SourceDead { source, reason } => {
            Some(format!("! Source {source} dead: {reason}"))
        }
        DownloadEvent::RateLimit {
            source,
            retry_after,
        } => Some(format!(
            "! Rate-limited on {source}, retry in {retry_after}s"
        )),
        DownloadEvent::CloudflareBlock { source, status } => {
            Some(format!("! Cloudflare blocked {source} (status={status})"))
        }
        DownloadEvent::DatLoadStart { console, dat_name } => {
            Some(format!("... Loading DAT for {console}: {dat_name}"))
        }
        DownloadEvent::DatLoadDone {
            console,
            games_loaded,
            detail,
            ..
        } => {
            if let Some(d) = detail.as_deref().filter(|d| !d.is_empty()) {
                Some(format!("... {d}"))
            } else {
                Some(format!(
                    "... DAT loaded for {console}: {games_loaded} games"
                ))
            }
        }
        DownloadEvent::ExtractionStart { filename, format } => {
            Some(format!("... Extracting {filename} ({format})"))
        }
        DownloadEvent::ExtractionDone { extracted_to, .. } => {
            Some(format!("... Extracted to {extracted_to}"))
        }
        DownloadEvent::GameBytes { .. } => None,
    }
}

/// Spawn a task that drains `rx` and prints verbose event lines.
pub fn spawn_verbose_listener(
    mut rx: broadcast::Receiver<DownloadEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if let Some(line) = format_verbose_event(&ev) {
                        println!("{line}");
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// Live `indicatif` progress bar controller for interactive TTY CLI downloads.
pub struct LiveDownloadDisplay {
    multi: MultiProgress,
    overall: ProgressBar,
    tasks: Arc<Mutex<HashMap<String, ProgressBar>>>,
}

impl LiveDownloadDisplay {
    pub fn new(shortname: &str, total_games: usize) -> Self {
        let multi = MultiProgress::new();
        let overall = multi.add(ProgressBar::new(total_games as u64));
        let style =
            ProgressStyle::with_template("{spinner:.cyan} [{prefix}] {pos}/{len} games  {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_bar());
        overall.set_style(style);
        overall.set_prefix(shortname.to_string());
        Self {
            multi,
            overall,
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn key_for(item_id: Option<&str>, game: &str) -> String {
        item_id.unwrap_or(game).to_string()
    }

    pub fn on_event(&self, ev: &DownloadEvent) {
        match ev {
            DownloadEvent::GameStart {
                game,
                source,
                item_id,
                ..
            } => {
                let key = Self::key_for(item_id.as_deref(), game);
                let pb = self.multi.add(ProgressBar::new_spinner());
                let style = ProgressStyle::with_template(
                    "  {spinner:.green} {msg} [{bar:24.cyan/dim}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar());
                pb.set_style(style);
                pb.set_message(format!("{game} [{source}]"));
                if let Ok(mut guard) = self.tasks.lock() {
                    guard.insert(key, pb);
                }
            }
            DownloadEvent::GameBytes {
                game,
                downloaded,
                total,
                item_id,
                ..
            } => {
                let key = Self::key_for(item_id.as_deref(), game);
                if let Ok(guard) = self.tasks.lock()
                    && let Some(pb) = guard.get(&key)
                {
                    if *total > 0 {
                        pb.set_length(*total);
                    }
                    pb.set_position(*downloaded);
                }
            }
            DownloadEvent::GameStage {
                game,
                stage,
                item_id,
                ..
            } => {
                let key = Self::key_for(item_id.as_deref(), game);
                if let Ok(guard) = self.tasks.lock()
                    && let Some(pb) = guard.get(&key)
                {
                    pb.set_message(format!("{game} ({stage})"));
                }
            }
            DownloadEvent::GameDone { game, item_id, .. }
            | DownloadEvent::GameUnverified { game, item_id, .. }
            | DownloadEvent::GameFailed { game, item_id, .. }
            | DownloadEvent::GameSkipped { game, item_id, .. }
            | DownloadEvent::GameCancelled { game, item_id, .. } => {
                let key = Self::key_for(item_id.as_deref(), game);
                if let Ok(mut guard) = self.tasks.lock()
                    && let Some(pb) = guard.remove(&key)
                {
                    pb.finish_and_clear();
                }
                self.overall.inc(1);
            }
            DownloadEvent::DatLoadStart { dat_name, .. } => {
                self.overall
                    .set_message(format!("Loading DAT {dat_name}..."));
            }
            DownloadEvent::DatLoadDone { games_loaded, .. } => {
                self.overall
                    .set_message(format!("DAT ready ({games_loaded} games)"));
            }
            _ => {}
        }
    }

    pub fn finish(&self) {
        if let Ok(mut guard) = self.tasks.lock() {
            for (_, pb) in guard.drain() {
                pb.finish_and_clear();
            }
        }
        self.overall.finish_and_clear();
    }
}

/// Spawn a task that drives a [`LiveDownloadDisplay`] from `rx` until closed.
pub fn spawn_live_listener(
    shortname: String,
    total_games: usize,
    mut rx: broadcast::Receiver<DownloadEvent>,
) -> tokio::task::JoinHandle<()> {
    let display = LiveDownloadDisplay::new(&shortname, total_games);
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => display.on_event(&ev),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        display.finish();
    })
}
