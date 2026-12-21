//! Run-scoped torrent coordinator and `DownloadSource` adapter backed by
//! loopback-only qBittorrent 5.2.x.
//!
//! Direct async Rust port of `retrofetch/torrent.py`.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use retrofetch_core::config::{Config, TorrentMode};
use retrofetch_core::events::{DownloadEvent, EventBus};
use retrofetch_core::fs_util::{atomic_write_text, is_regular_non_symlink};
use retrofetch_core::sanitize::sanitize_filename_for_dir;
use retrofetch_core::state::{
    GameEntry, GameStatus, State, TerminalOutcome, TransferPhase, VerificationStatus, save_state,
};

use crate::http::{USER_AGENT, ensure_crypto_provider};
#[allow(unused_imports)]
use crate::qbittorrent::{
    ExclusiveFileLock, MAX_METADATA_BYTES, ManagedPaths, ManagedProcess,
    QBITTORRENT_INSTALLER_SHA256, QBITTORRENT_INSTALLER_URL, QBITTORRENT_LINUX_APPIMAGE_SHA256,
    QBITTORRENT_LINUX_APPIMAGE_URL, QBITTORRENT_LINUX_APPIMAGES, QBITTORRENT_MACOS_DMG_SHA256,
    QBITTORRENT_MACOS_DMG_URL, QBITTORRENT_PACKAGE_ID, QBITTORRENT_PUBLISHER, QBITTORRENT_VERSION,
    QbittorrentClient, QbittorrentError, TorrentMetadata, discover_qbittorrent, generate_api_key,
    managed_paths, start_managed, winget_install_command, winget_show_command,
};
use crate::transfer::{active_event_bus, finalize_staged_candidate, validate_candidate_file};
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceError, SourceResult,
};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_secs(5);
const FREE_SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
const INSTALLER_MAX_BYTES: usize = 256 * 1024 * 1024;
const SETUP_MARKER: &str = "consent-v1";
const RUNTIME_RECORD: &str = "runtime.json";

static INFOHASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("valid INFOHASH_RE"));
static TAG_ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Callback invoked when managed qBittorrent setup requires user consent.
pub type SetupCallback = Arc<dyn Fn() -> bool + Send + Sync>;

/// Progress callback `(stage_message, bytes_done, bytes_total)` for dependency installers.
pub type InstallProgressCallback = Arc<dyn Fn(&str, u64, Option<u64>) + Send + Sync>;

/// Record that the user explicitly accepted managed qBittorrent / P2P legal notice.
pub fn write_setup_consent() -> SourceResult<PathBuf> {
    let paths = managed_paths(None)?;
    fs::create_dir_all(&paths.root).map_err(|err| {
        SourceError::unavailable(format!("failed to create managed directory: {err}"))
    })?;
    let consent = paths.root.join(SETUP_MARKER);
    atomic_write_text(
        &consent,
        "P2P and qBittorrent legal notice accepted\n",
        true,
    )
    .map_err(|err| SourceError::unavailable(format!("failed to write consent marker: {err}")))?;
    Ok(consent)
}

/// Stream-download an official installer artifact, verify its SHA-256, and atomically move into place.
pub async fn download_verified_artifact(
    url: &str,
    expected_sha256: Option<&str>,
    dest: &Path,
    max_bytes: usize,
    stage_label: &str,
    progress: Option<&InstallProgressCallback>,
) -> SourceResult<PathBuf> {
    ensure_crypto_provider();
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            SourceError::unavailable(format!("failed to create installer directory: {err}"))
        })?;
    }
    let temporary = dest.with_extension("download");

    if let Some(cb) = progress {
        cb(&format!("Downloading {stage_label}…"), 0, None);
    }

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|err| {
            SourceError::unavailable(format!("{stage_label} HTTP client init failed: {err}"))
        })?;

    let response = client
        .get(url)
        .send()
        .await
        .and_then(|resp| resp.error_for_status())
        .map_err(|err| SourceError::unavailable(format!("{stage_label} download failed: {err}")))?;

    let total_expected = response.content_length();
    if let Some(expected_len) = total_expected
        && expected_len > max_bytes as u64
    {
        return Err(SourceError::permanent(format!(
            "{stage_label} exceeded the maximum allowed size"
        )));
    }

    let mut file = tokio::fs::File::create(&temporary).await.map_err(|err| {
        SourceError::unavailable(format!("{stage_label} file create failed: {err}"))
    })?;
    let mut digest = Sha256::new();
    let mut total: usize = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(err) => {
                drop(file);
                let _ = fs::remove_file(&temporary);
                return Err(SourceError::unavailable(format!(
                    "{stage_label} download interrupted: {err}"
                )));
            }
        };
        total = total.saturating_add(chunk.len());
        if total > max_bytes {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return Err(SourceError::permanent(format!(
                "{stage_label} exceeded the maximum allowed size"
            )));
        }
        digest.update(&chunk);
        if let Err(err) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return Err(SourceError::unavailable(format!(
                "{stage_label} write failed: {err}"
            )));
        }
        if let Some(cb) = progress {
            cb(
                &format!("Downloading {stage_label}…"),
                total as u64,
                total_expected,
            );
        }
    }
    drop(file);

    if let Some(expected_hex) = expected_sha256 {
        if let Some(cb) = progress {
            cb(
                &format!("Verifying SHA-256 for {stage_label}…"),
                total as u64,
                total_expected,
            );
        }
        let actual_hex = hex::encode(digest.finalize());
        if !actual_hex.eq_ignore_ascii_case(expected_hex) {
            let _ = fs::remove_file(&temporary);
            return Err(SourceError::permanent(format!(
                "{stage_label} SHA-256 verification failed"
            )));
        }
    }

    fs::rename(&temporary, dest).map_err(|err| {
        let _ = fs::remove_file(&temporary);
        SourceError::unavailable(format!("could not finalize {stage_label}: {err}"))
    })?;
    Ok(dest.to_path_buf())
}

/// One logical item within a single-collection torrent batch.
#[derive(Debug, Clone)]
pub struct TorrentBatchItem {
    pub candidate: DownloadCandidate,
    pub target_dir: PathBuf,
    pub game_title: String,
    pub item_id: String,
}

/// Verified staged torrent file ready for atomic finalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTorrent {
    pub staged_path: PathBuf,
    pub staging_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManagedRuntimeRecord {
    api_key: String,
    port: u16,
    executable: PathBuf,
    pid: Option<u32>,
    launch_time: Option<i64>,
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    let mut produced = 0usize;
    while produced < bytes {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(TAG_ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed));
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        h.write_u64(nanos);
        h.write_u32(std::process::id());
        let chunk = h.finish().to_le_bytes();
        for b in chunk {
            if produced >= bytes {
                break;
            }
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
            produced += 1;
        }
    }
    out
}

/// Validate `winget show` output against the pinned qBittorrent release metadata.
pub fn validate_winget_show(output: &str) -> SourceResult<()> {
    let installer_prefix = QBITTORRENT_INSTALLER_URL
        .rsplit_once("/download")
        .map_or(QBITTORRENT_INSTALLER_URL, |(prefix, _)| prefix);
    let version_line = format!("Version: {QBITTORRENT_VERSION}");
    let publisher_line = format!("Publisher: {QBITTORRENT_PUBLISHER}");
    let required = [
        QBITTORRENT_PACKAGE_ID,
        version_line.as_str(),
        publisher_line.as_str(),
        installer_prefix,
        QBITTORRENT_INSTALLER_SHA256,
    ];
    let folded = output.to_ascii_lowercase();
    if required
        .iter()
        .any(|needle| !folded.contains(&needle.to_ascii_lowercase()))
    {
        return Err(SourceError::permanent(
            "WinGet qBittorrent package identity did not match the pinned release",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn run_hidden_command(command: &[String]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new(&command[0])
        .args(&command[1..])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
}

/// Validate then install the pinned WinGet qBittorrent package after user consent.
pub fn install_qbittorrent_winget() -> SourceResult<PathBuf> {
    #[cfg(not(windows))]
    {
        Err(SourceError::unavailable(
            "WinGet qBittorrent setup is only available on Windows",
        ))
    }
    #[cfg(windows)]
    {
        let show_cmd = winget_show_command(QBITTORRENT_VERSION, "winget")?;
        let shown = run_hidden_command(&show_cmd).map_err(|_| {
            SourceError::unavailable("WinGet is unavailable; use the verified installer option")
        })?;
        if !shown.status.success() {
            let err_out = String::from_utf8_lossy(&shown.stderr);
            let std_out = String::from_utf8_lossy(&shown.stdout);
            let detail = if err_out.trim().is_empty() {
                std_out.trim()
            } else {
                err_out.trim()
            };
            return Err(SourceError::permanent(format!(
                "WinGet could not verify qBittorrent: {detail}"
            )));
        }
        let stdout_text = String::from_utf8_lossy(&shown.stdout);
        validate_winget_show(&stdout_text)?;
        if let Some(executable) = discover_qbittorrent(None)? {
            return Ok(executable);
        }
        let install_cmd = winget_install_command(QBITTORRENT_VERSION, "winget")?;
        let installed = run_hidden_command(&install_cmd)
            .map_err(|_| SourceError::unavailable("qBittorrent installation did not finish"))?;
        if !installed.status.success() {
            let err_out = String::from_utf8_lossy(&installed.stderr);
            let std_out = String::from_utf8_lossy(&installed.stdout);
            let detail = if err_out.trim().is_empty() {
                std_out.trim()
            } else {
                err_out.trim()
            };
            return Err(SourceError::permanent(format!(
                "WinGet qBittorrent install failed: {detail}"
            )));
        }
        discover_qbittorrent(None)?.ok_or_else(|| {
            SourceError::unavailable("qBittorrent installed but its executable was not found")
        })
    }
}

/// Download the pinned official Windows installer, verify its SHA-256, and open its visible UI.
pub async fn install_qbittorrent_official() -> SourceResult<PathBuf> {
    #[cfg(not(windows))]
    {
        Err(SourceError::unavailable(
            "The automatic qBittorrent installer is only available on Windows",
        ))
    }
    #[cfg(windows)]
    {
        ensure_crypto_provider();
        let paths = managed_paths(None)?;
        let cache = paths.root.join("installer");
        fs::create_dir_all(&cache).map_err(|err| {
            SourceError::unavailable(format!("failed to create installer directory: {err}"))
        })?;
        let installer = cache.join(format!("qbittorrent_{QBITTORRENT_VERSION}_x64_setup.exe"));
        let temporary = installer.with_extension("download");

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .no_proxy()
            .build()
            .map_err(|err| {
                SourceError::unavailable(format!(
                    "official qBittorrent installer download failed: {err}"
                ))
            })?;

        let response = client
            .get(QBITTORRENT_INSTALLER_URL)
            .send()
            .await
            .and_then(|resp| resp.error_for_status())
            .map_err(|err| {
                SourceError::unavailable(format!(
                    "official qBittorrent installer download failed: {err}"
                ))
            })?;

        let mut file = tokio::fs::File::create(&temporary).await.map_err(|err| {
            SourceError::unavailable(format!(
                "official qBittorrent installer download failed: {err}"
            ))
        })?;
        let mut digest = Sha256::new();
        let mut total = 0usize;
        let mut stream = response.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(err) => {
                    drop(file);
                    let _ = fs::remove_file(&temporary);
                    return Err(SourceError::unavailable(format!(
                        "official qBittorrent installer download failed: {err}"
                    )));
                }
            };
            total = total.saturating_add(chunk.len());
            if total > INSTALLER_MAX_BYTES {
                drop(file);
                let _ = fs::remove_file(&temporary);
                return Err(SourceError::permanent(
                    "qBittorrent installer exceeded the expected size",
                ));
            }
            digest.update(&chunk);
            if let Err(err) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
                drop(file);
                let _ = fs::remove_file(&temporary);
                return Err(SourceError::unavailable(format!(
                    "official qBittorrent installer download failed: {err}"
                )));
            }
        }
        drop(file);

        let actual_hex = hex::encode(digest.finalize());
        if actual_hex != QBITTORRENT_INSTALLER_SHA256 {
            let _ = fs::remove_file(&temporary);
            return Err(SourceError::permanent(
                "qBittorrent installer SHA-256 mismatch",
            ));
        }
        fs::rename(&temporary, &installer).map_err(|err| {
            let _ = fs::remove_file(&temporary);
            SourceError::unavailable(format!("could not finalize qBittorrent installer: {err}"))
        })?;

        let status = tokio::process::Command::new(&installer)
            .status()
            .await
            .map_err(|err| {
                SourceError::unavailable(format!("could not open qBittorrent installer: {err}"))
            })?;
        if !status.success() {
            return Err(SourceError::permanent(
                "qBittorrent installer was cancelled or failed",
            ));
        }
        discover_qbittorrent(None)?.ok_or_else(|| {
            SourceError::unavailable("qBittorrent installer finished but the program was not found")
        })
    }
}

/// Verify a downloaded official Linux AppImage and copy it into Retrofetch app data.
pub fn install_qbittorrent_appimage(downloads_dir: Option<&Path>) -> SourceResult<PathBuf> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = downloads_dir;
        Err(SourceError::unavailable(
            "AppImage qBittorrent setup is only available on Linux",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;

        let downloads = match downloads_dir {
            Some(dir) => dir.to_path_buf(),
            None => std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("Downloads"),
        };
        for &(name, expected_digest) in QBITTORRENT_LINUX_APPIMAGES {
            let source = downloads.join(name);
            if !source.is_file() {
                continue;
            }
            let meta = fs::metadata(&source).map_err(|err| {
                SourceError::unavailable(format!("failed to stat qBittorrent AppImage: {err}"))
            })?;
            if meta.len() > INSTALLER_MAX_BYTES as u64 {
                return Err(SourceError::unavailable(
                    "qBittorrent AppImage exceeded the expected size",
                ));
            }
            let mut handle = fs::File::open(&source).map_err(|err| {
                SourceError::unavailable(format!("failed to read qBittorrent AppImage: {err}"))
            })?;
            let mut digest = Sha256::new();
            let mut buf = vec![0u8; 1024 * 1024];
            loop {
                let n = handle.read(&mut buf).map_err(|err| {
                    SourceError::unavailable(format!("failed to read qBittorrent AppImage: {err}"))
                })?;
                if n == 0 {
                    break;
                }
                digest.update(&buf[..n]);
            }
            if hex::encode(digest.finalize()) != expected_digest {
                return Err(SourceError::permanent(
                    "qBittorrent AppImage checksum did not match the official release",
                ));
            }
            let target_dir = managed_paths(None)?.root.join("bin");
            fs::create_dir_all(&target_dir).map_err(|err| {
                SourceError::unavailable(format!("failed to create AppImage directory: {err}"))
            })?;
            let target = target_dir.join(name);
            let temporary = target.with_extension("download");
            let copy_res = (|| -> std::io::Result<()> {
                fs::copy(&source, &temporary)?;
                fs::set_permissions(&temporary, fs::Permissions::from_mode(0o700))?;
                fs::rename(&temporary, &target)?;
                Ok(())
            })();
            let _ = fs::remove_file(&temporary);
            copy_res.map_err(|err| {
                SourceError::unavailable(format!("qBittorrent AppImage copy failed: {err}"))
            })?;
            return discover_qbittorrent(Some(&target))?.ok_or_else(|| {
                SourceError::unavailable("qBittorrent AppImage could not be prepared")
            });
        }
        Err(SourceError::unavailable(format!(
            "Download qBittorrent {QBITTORRENT_VERSION} from the official page, then retry"
        )))
    }
}

/// Download, SHA-256-verify, and install official qBittorrent 5.2.3 DMG into Retrofetch's
/// app-private managed directory on macOS (no Homebrew or sudo required).
pub async fn install_qbittorrent_macos(
    progress: Option<InstallProgressCallback>,
) -> SourceResult<PathBuf> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = progress;
        Err(SourceError::unavailable(
            "macOS DMG qBittorrent auto-setup is only available on macOS",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let paths = managed_paths(None)?;
        let cache = paths.root.join("installer");
        let dmg_path = cache.join(format!("qbittorrent-{QBITTORRENT_VERSION}.dmg"));
        download_verified_artifact(
            QBITTORRENT_MACOS_DMG_URL,
            Some(QBITTORRENT_MACOS_DMG_SHA256),
            &dmg_path,
            INSTALLER_MAX_BYTES,
            &format!("qBittorrent {QBITTORRENT_VERSION} (macOS)"),
            progress.as_ref(),
        )
        .await?;

        let app_dir = paths.root.join("app");
        let progress_cb = progress.clone();
        let exec_path = tokio::task::spawn_blocking(move || -> SourceResult<PathBuf> {
            if let Some(cb) = &progress_cb {
                cb("Mounting & extracting qBittorrent.app…", 0, None);
            }
            fs::create_dir_all(&app_dir).map_err(|err| {
                SourceError::unavailable(format!("failed to create managed app dir: {err}"))
            })?;

            let mount_tmp = tempfile::Builder::new()
                .prefix("retrofetch-qbt-dmg-")
                .tempdir()
                .map_err(|err| {
                    SourceError::unavailable(format!("failed to create temp mountpoint: {err}"))
                })?;
            let mount_path = mount_tmp.path().to_path_buf();

            let attach = std::process::Command::new("hdiutil")
                .args([
                    "attach",
                    "-nobrowse",
                    "-readonly",
                    "-noverify",
                    "-mountpoint",
                ])
                .arg(&mount_path)
                .arg(&dmg_path)
                .output()
                .map_err(|err| {
                    SourceError::unavailable(format!("failed to invoke hdiutil: {err}"))
                })?;
            if !attach.status.success() {
                let stderr = String::from_utf8_lossy(&attach.stderr).trim().to_string();
                return Err(SourceError::unavailable(format!(
                    "failed to mount qBittorrent DMG: {stderr}"
                )));
            }

            // Always detach the DMG even if copying or verification fails.
            struct DetachGuard(PathBuf);
            impl Drop for DetachGuard {
                fn drop(&mut self) {
                    let _ = std::process::Command::new("hdiutil")
                        .args(["detach", "-force"])
                        .arg(&self.0)
                        .output();
                }
            }
            let _detach_guard = DetachGuard(mount_path.clone());

            let src_app = fs::read_dir(&mount_path)
                .map_err(|err| {
                    SourceError::unavailable(format!("failed to read mounted DMG: {err}"))
                })?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("qbittorrent.app"))
                })
                .ok_or_else(|| {
                    SourceError::permanent("mounted DMG did not contain qBittorrent.app")
                })?;

            let staging_app = app_dir.join(".staging-qBittorrent.app");
            let target_app = app_dir.join("qBittorrent.app");
            let backup_app = app_dir.join(".prev-qBittorrent.app");
            let _ = fs::remove_dir_all(&staging_app);
            let _ = fs::remove_dir_all(&backup_app);

            if let Some(cb) = &progress_cb {
                cb(
                    "Installing qBittorrent.app into Retrofetch managed dir…",
                    0,
                    None,
                );
            }
            let ditto = std::process::Command::new("ditto")
                .arg(&src_app)
                .arg(&staging_app)
                .output()
                .map_err(|err| {
                    SourceError::unavailable(format!("failed to copy qBittorrent.app: {err}"))
                })?;
            if !ditto.status.success() {
                let _ = fs::remove_dir_all(&staging_app);
                let stderr = String::from_utf8_lossy(&ditto.stderr).trim().to_string();
                return Err(SourceError::unavailable(format!(
                    "ditto failed copying qBittorrent.app: {stderr}"
                )));
            }

            // Clear quarantine xattr if present so headless child launch is not blocked.
            let _ = std::process::Command::new("xattr")
                .args(["-dr", "com.apple.quarantine"])
                .arg(&staging_app)
                .output();

            if target_app.exists() {
                let _ = fs::rename(&target_app, &backup_app);
            }
            if let Err(err) = fs::rename(&staging_app, &target_app) {
                if backup_app.exists() {
                    let _ = fs::rename(&backup_app, &target_app);
                }
                let _ = fs::remove_dir_all(&staging_app);
                return Err(SourceError::unavailable(format!(
                    "failed to finalize qBittorrent.app: {err}"
                )));
            }
            let _ = fs::remove_dir_all(&backup_app);
            let _ = fs::remove_file(&dmg_path);

            let exec = target_app
                .join("Contents")
                .join("MacOS")
                .join("qbittorrent");
            discover_qbittorrent(Some(&exec))?.ok_or_else(|| {
                SourceError::unavailable("qBittorrent.app installed but executable was not found")
            })
        })
        .await
        .map_err(|err| SourceError::unavailable(format!("install worker failed: {err}")))??;

        let _ = write_setup_consent();
        if let Some(cb) = &progress {
            cb(
                &format!("qBittorrent {QBITTORRENT_VERSION} ready"),
                1,
                Some(1),
            );
        }
        Ok(exec_path)
    }
}

/// Auto-install verified official qBittorrent 5.2.3 AppImage on Linux (`x86_64`), checking
/// `downloads_dir` first and otherwise downloading directly from the official release mirror.
pub async fn install_qbittorrent_appimage_async(
    downloads_dir: Option<&Path>,
    progress: Option<InstallProgressCallback>,
) -> SourceResult<PathBuf> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (downloads_dir, progress);
        Err(SourceError::unavailable(
            "AppImage qBittorrent auto-setup is only available on Linux",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(path) = install_qbittorrent_appimage(downloads_dir) {
            let _ = write_setup_consent();
            return Ok(path);
        }
        if !cfg!(target_arch = "x86_64") {
            return Err(SourceError::unavailable(
                "Official qBittorrent AppImage is x86_64-only; install qbittorrent-nox via your distro package manager",
            ));
        }
        use std::os::unix::fs::PermissionsExt;
        let paths = managed_paths(None)?;
        let bin_dir = paths.root.join("bin");
        let target = bin_dir.join(format!("qbittorrent-{QBITTORRENT_VERSION}_x86_64.AppImage"));
        download_verified_artifact(
            QBITTORRENT_LINUX_APPIMAGE_URL,
            Some(QBITTORRENT_LINUX_APPIMAGE_SHA256),
            &target,
            INSTALLER_MAX_BYTES,
            &format!("qBittorrent {QBITTORRENT_VERSION} AppImage"),
            progress.as_ref(),
        )
        .await?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).map_err(|err| {
            SourceError::unavailable(format!("failed to chmod qBittorrent AppImage: {err}"))
        })?;
        let exec = discover_qbittorrent(Some(&target))?.ok_or_else(|| {
            SourceError::unavailable("qBittorrent AppImage installed but could not be verified")
        })?;
        let _ = write_setup_consent();
        if let Some(cb) = &progress {
            cb(
                &format!("qBittorrent {QBITTORRENT_VERSION} ready"),
                1,
                Some(1),
            );
        }
        Ok(exec)
    }
}

/// Unified cross-platform one-click auto-installer for pinned qBittorrent 5.2.3.
///
/// Reuses an existing valid install if already present, otherwise installs into Retrofetch's
/// managed app directory (macOS/Linux) or via WinGet / verified official installer (Windows),
/// and records setup consent.
pub async fn auto_install_qbittorrent(
    explicit: Option<&Path>,
    progress: Option<InstallProgressCallback>,
) -> SourceResult<PathBuf> {
    if let Some(existing) = discover_qbittorrent(explicit)? {
        let _ = write_setup_consent();
        if let Some(cb) = &progress {
            cb("qBittorrent already installed", 1, Some(1));
        }
        return Ok(existing);
    }

    #[cfg(target_os = "macos")]
    {
        install_qbittorrent_macos(progress).await
    }
    #[cfg(target_os = "linux")]
    {
        install_qbittorrent_appimage_async(None, progress).await
    }
    #[cfg(windows)]
    {
        if let Some(cb) = &progress {
            cb("Installing qBittorrent 5.2.3 via WinGet…", 0, None);
        }
        let winget_res = tokio::task::spawn_blocking(install_qbittorrent_winget)
            .await
            .map_err(|err| SourceError::unavailable(format!("WinGet worker failed: {err}")))?;
        match winget_res {
            Ok(exec) => {
                let _ = write_setup_consent();
                if let Some(cb) = &progress {
                    cb(
                        &format!("qBittorrent {QBITTORRENT_VERSION} ready"),
                        1,
                        Some(1),
                    );
                }
                Ok(exec)
            }
            Err(_) => {
                if let Some(cb) = &progress {
                    cb(
                        "WinGet unavailable — downloading official installer…",
                        0,
                        None,
                    );
                }
                let exec = install_qbittorrent_official().await?;
                let _ = write_setup_consent();
                if let Some(cb) = &progress {
                    cb(
                        &format!("qBittorrent {QBITTORRENT_VERSION} ready"),
                        1,
                        Some(1),
                    );
                }
                Ok(exec)
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = progress;
        Err(SourceError::unavailable(format!(
            "Automatic qBittorrent setup is not supported on this OS; install from {QBITTORRENT_DOWNLOAD_URL}"
        )))
    }
}

fn free_loopback_port() -> SourceResult<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|err| {
        SourceError::unavailable(format!("failed to allocate local loopback port: {err}"))
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| SourceError::unavailable(format!("failed to read local port: {err}")))?
        .port();
    Ok(port)
}

fn write_runtime_record(path: &Path, record: &ManagedRuntimeRecord) -> SourceResult<()> {
    let payload = serde_json::to_string(record).map_err(|err| {
        SourceError::permanent(format!("failed to serialize runtime record: {err}"))
    })?;
    atomic_write_text(path, &payload, true).map_err(|err| {
        SourceError::unavailable(format!("failed to write runtime record: {err}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn read_runtime_record(path: &Path) -> Option<ManagedRuntimeRecord> {
    let raw = fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    let api_key = obj.get("api_key")?.as_str()?.to_string();
    let port_u64 = obj.get("port")?.as_u64()?;
    if !(1..=65535).contains(&port_u64) {
        return None;
    }
    let port = port_u64 as u16;
    let executable = PathBuf::from(obj.get("executable")?.as_str()?);
    if !executable.is_absolute() {
        return None;
    }
    let pid = match obj.get("pid") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let p = v.as_u64()?;
            if p == 0 || p > u32::MAX as u64 {
                return None;
            }
            Some(p as u32)
        }
    };
    let launch_time = match obj.get("launch_time") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let t = v.as_i64()?;
            if t <= 0 {
                return None;
            }
            Some(t)
        }
    };
    if pid.is_some() != launch_time.is_some() {
        return None;
    }
    Some(ManagedRuntimeRecord {
        api_key,
        port,
        executable,
        pid,
        launch_time,
    })
}

#[cfg(windows)]
fn windows_process_identity(pid: u32) -> SourceResult<(PathBuf, i64)> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let system_root = std::env::var("SystemRoot")
        .map_err(|_| SourceError::permanent("Windows process identity is unavailable"))?;
    let powershell = PathBuf::from(system_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if !powershell.is_file() {
        return Err(SourceError::permanent("Windows PowerShell is unavailable"));
    }
    let script = "$p=Get-Process -Id ([int]$env:RETROFETCH_QB_PID) -ErrorAction Stop;\
        [pscustomobject]@{path=[string]$p.Path;\
        launch_time=([DateTimeOffset]$p.StartTime.ToUniversalTime())\
        .ToUnixTimeSeconds()}|ConvertTo-Json -Compress";
    let output = std::process::Command::new(&powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .env("RETROFETCH_QB_PID", pid.to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|_| SourceError::permanent("could not verify the managed qBittorrent process"))?;
    if !output.status.success() {
        return Err(SourceError::permanent(
            "could not verify the managed qBittorrent process",
        ));
    }
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| SourceError::permanent("could not verify the managed qBittorrent process"))?;
    let raw_path = payload
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            SourceError::permanent("could not verify the managed qBittorrent process")
        })?;
    let launch_time = payload
        .get("launch_time")
        .and_then(|v| v.as_i64())
        .filter(|&t| t > 0)
        .ok_or_else(|| {
            SourceError::permanent("could not verify the managed qBittorrent process")
        })?;
    let exe = PathBuf::from(raw_path);
    if !exe.is_absolute() {
        return Err(SourceError::permanent(
            "could not verify the managed qBittorrent process",
        ));
    }
    let resolved = fs::canonicalize(&exe)
        .map_err(|_| SourceError::permanent("could not verify the managed qBittorrent process"))?;
    Ok((resolved, launch_time))
}

fn available_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let output = std::process::Command::new("df")
            .arg("-Pk")
            .arg(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let data_line = text.lines().nth(1)?;
        let cols: Vec<&str> = data_line.split_whitespace().collect();
        // POSIX df -Pk columns: Filesystem 1024-blocks Used Available Capacity Mounted-on
        let avail_kb: u64 = cols.get(3)?.parse().ok()?;
        avail_kb.checked_mul(1024)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                directory_name: *const u16,
                free_bytes_available: *mut u64,
                total_number_of_bytes: *mut u64,
                total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok != 0 { Some(free_avail) } else { None }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

fn job_tags(job: &serde_json::Map<String, serde_json::Value>) -> HashSet<String> {
    job.get("tags")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn normalize_nonexistent_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut existing = path.to_path_buf();
    let mut tail = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
        if !existing.pop() {
            break;
        }
    }
    let mut base = fs::canonicalize(&existing).unwrap_or(existing);
    for comp in tail.into_iter().rev() {
        base.push(comp);
    }
    base
}

fn update_item_state(
    state: &Arc<StdMutex<State>>,
    title: &str,
    item_id: &str,
    roms_root: Option<&Path>,
    mutate: impl FnOnce(&mut GameEntry),
) {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let idx = guard
        .games
        .iter()
        .position(|g| g.item_id.as_deref() == Some(item_id))
        .or_else(|| {
            guard
                .games
                .iter()
                .position(|g| g.item_id.is_none() && g.title == title)
        });
    let entry = match idx {
        Some(i) => &mut guard.games[i],
        None => {
            let mut e = GameEntry::new(title);
            e.item_id = Some(item_id.to_string());
            guard.games.push(e);
            let last = guard.games.len() - 1;
            &mut guard.games[last]
        }
    };
    entry.item_id = Some(item_id.to_string());
    mutate(entry);
    if let Some(root) = roms_root {
        let _ = save_state(&mut guard, root);
    }
}

fn persist_state(state: &Arc<StdMutex<State>>, roms_root: &Path) -> std::io::Result<()> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    save_state(&mut guard, roms_root).map(|_| ())
}

fn preferences_are_managed_safe(prefs: &serde_json::Map<String, serde_json::Value>) -> bool {
    let addr = prefs
        .get("web_ui_address")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let web_ui_upnp = prefs
        .get("web_ui_upnp")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let upnp = prefs.get("upnp").and_then(|v| v.as_bool()).unwrap_or(false);
    let bypass_local_auth = prefs
        .get("bypass_local_auth")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    matches!(addr, "127.0.0.1" | "::1" | "localhost") && !web_ui_upnp && !upnp && !bypass_local_auth
}

struct ParsedCandidateFields {
    url: String,
    infohash: String,
    internal_path: String,
    file_index: usize,
    torrent_name: String,
    torrent_bytes: Option<Vec<u8>>,
}

struct SelectedItem {
    item: TorrentBatchItem,
    internal_path: String,
    qbittorrent_path: String,
    file_index: usize,
    length: u64,
}

#[derive(Default)]
struct CoordinatorRuntime {
    client: Option<QbittorrentClient>,
    managed: Option<ManagedProcess>,
    reattached_lock: Option<ExclusiveFileLock>,
    reattached_port: Option<u16>,
    runtime_record: Option<PathBuf>,
    setup_decision: Option<bool>,
    closed: bool,
}

/// One run-scoped owner for qBittorrent setup, transfer, cancellation, and shutdown.
pub struct TorrentCoordinator {
    pub config: Config,
    stop_token: Option<CancellationToken>,
    setup_callback: Option<SetupCallback>,
    api_key: Option<String>,
    runtime: AsyncMutex<CoordinatorRuntime>,
    hash_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    active: StdMutex<HashSet<String>>,
    poll_interval: Duration,
    free_space_override: Option<u64>,
}

impl TorrentCoordinator {
    pub fn new(config: Config, stop_token: Option<CancellationToken>) -> Self {
        Self {
            config,
            stop_token,
            setup_callback: None,
            api_key: None,
            runtime: AsyncMutex::new(CoordinatorRuntime::default()),
            hash_locks: StdMutex::new(HashMap::new()),
            active: StdMutex::new(HashSet::new()),
            poll_interval: DEFAULT_POLL_INTERVAL,
            free_space_override: None,
        }
    }

    pub fn with_setup_callback(mut self, callback: SetupCallback) -> Self {
        self.setup_callback = Some(callback);
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    pub fn with_client(self, client: QbittorrentClient) -> Self {
        let rt = CoordinatorRuntime {
            client: Some(client),
            ..CoordinatorRuntime::default()
        };
        Self {
            runtime: AsyncMutex::new(rt),
            ..self
        }
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    #[cfg(test)]
    fn with_free_space_override(mut self, free_bytes: u64) -> Self {
        self.free_space_override = Some(free_bytes);
        self
    }

    fn check_stopped(&self, message: &str) -> SourceResult<()> {
        if self
            .stop_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(SourceError::cancelled(message));
        }
        Ok(())
    }

    async fn sleep_or_cancel(&self, delay: Duration, cancel_msg: &str) -> SourceResult<()> {
        if let Some(token) = &self.stop_token {
            tokio::select! {
                _ = token.cancelled() => Err(SourceError::cancelled(cancel_msg)),
                _ = tokio::time::sleep(delay) => Ok(()),
            }
        } else {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }

    async fn lock_for(&self, infohash: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.hash_locks.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(infohash.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn reattach_managed(
        &self,
        paths: &ManagedPaths,
        rt: &mut CoordinatorRuntime,
    ) -> SourceResult<Option<QbittorrentClient>> {
        let record_path = paths.root.join(RUNTIME_RECORD);
        let Some(record) = read_runtime_record(&record_path) else {
            let _ = fs::remove_file(&record_path);
            return Ok(None);
        };
        let mut lock = ExclusiveFileLock::new(paths.lock.clone());
        lock.acquire().map_err(SourceError::from)?;

        let verify_identity = || -> SourceResult<()> {
            if record.pid.is_none() || record.launch_time.is_none() {
                return Err(SourceError::permanent(
                    "managed qBittorrent runtime identity is incomplete",
                ));
            }
            let verified = discover_qbittorrent(Some(&record.executable)).map_err(|err| {
                SourceError::permanent(format!(
                    "could not verify managed qBittorrent identity: {err}"
                ))
            })?;
            let resolved_rec = fs::canonicalize(&record.executable).map_err(|err| {
                SourceError::permanent(format!(
                    "could not verify managed qBittorrent identity: {err}"
                ))
            })?;
            if verified.as_deref() != Some(resolved_rec.as_path()) {
                return Err(SourceError::permanent(
                    "managed qBittorrent executable identity changed",
                ));
            }
            let profile = fs::read_to_string(&paths.config).map_err(|err| {
                SourceError::permanent(format!(
                    "could not verify managed qBittorrent identity: {err}"
                ))
            })?;
            if !profile.contains(&format!("WebUI\\APIKey={}\n", record.api_key)) {
                return Err(SourceError::permanent(
                    "managed qBittorrent profile identity changed",
                ));
            }
            Ok(())
        };

        if let Err(err) = verify_identity() {
            lock.release();
            return Err(err);
        }

        let client = match QbittorrentClient::new(
            &format!("http://127.0.0.1:{}", record.port),
            &record.api_key,
        ) {
            Ok(c) => c,
            Err(err) => {
                lock.release();
                return Err(SourceError::permanent(format!(
                    "could not authenticate the existing managed qBittorrent: {err}"
                )));
            }
        };

        let mut last_error: Option<QbittorrentError> = None;
        for _ in 0..10 {
            if let Err(cancel) = self.check_stopped("torrent setup cancelled") {
                lock.release();
                return Err(cancel);
            }
            match client.assert_ready().await {
                Ok(_) => {
                    let launch_time = match client.process_launch_time().await {
                        Ok(t) => t,
                        Err(err) if err.is_unavailable() => {
                            last_error = Some(err);
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            continue;
                        }
                        Err(err) => {
                            lock.release();
                            return Err(SourceError::permanent(format!(
                                "could not authenticate the existing managed qBittorrent: {err}"
                            )));
                        }
                    };
                    if Some(launch_time) != record.launch_time {
                        lock.release();
                        return Err(SourceError::permanent(
                            "managed qBittorrent launch identity changed",
                        ));
                    }
                    #[cfg(windows)]
                    {
                        if let (Some(pid), Some(rec_lt)) = (record.pid, record.launch_time) {
                            let (proc_path, proc_lt) = match windows_process_identity(pid) {
                                Ok(v) => v,
                                Err(err) => {
                                    lock.release();
                                    return Err(err);
                                }
                            };
                            let rec_exe = fs::canonicalize(&record.executable).map_err(|_| {
                                SourceError::permanent(
                                    "managed qBittorrent process identity changed",
                                )
                            })?;
                            if proc_path != rec_exe || (proc_lt - rec_lt).abs() > 1 {
                                lock.release();
                                return Err(SourceError::permanent(
                                    "managed qBittorrent process identity changed",
                                ));
                            }
                        }
                    }
                    let prefs = match client.preferences().await {
                        Ok(p) => p,
                        Err(err) if err.is_unavailable() => {
                            last_error = Some(err);
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            continue;
                        }
                        Err(err) => {
                            lock.release();
                            return Err(SourceError::permanent(format!(
                                "could not authenticate the existing managed qBittorrent: {err}"
                            )));
                        }
                    };
                    if !preferences_are_managed_safe(&prefs) {
                        lock.release();
                        return Err(SourceError::permanent(
                            "owned qBittorrent profile is no longer loopback/auth safe",
                        ));
                    }
                    rt.reattached_lock = Some(lock);
                    rt.reattached_port = Some(record.port);
                    rt.runtime_record = Some(record_path);
                    rt.client = Some(client.clone());
                    return Ok(Some(client));
                }
                Err(err) if err.is_unavailable() => {
                    last_error = Some(err);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(err) => {
                    lock.release();
                    return Err(SourceError::permanent(format!(
                        "could not authenticate the existing managed qBittorrent: {err}"
                    )));
                }
            }
        }

        lock.release();
        let addr: SocketAddr = format!("127.0.0.1:{}", record.port).parse().unwrap();
        if TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err() {
            let _ = fs::remove_file(&record_path);
            return Ok(None);
        }
        Err(SourceError::permanent(format!(
            "managed qBittorrent is running but unavailable: {}",
            last_error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".into())
        )))
    }

    async fn ensure_client(&self) -> SourceResult<QbittorrentClient> {
        let mut rt = self.runtime.lock().await;
        if let Some(client) = &rt.client {
            return Ok(client.clone());
        }

        match self.config.torrent_mode {
            TorrentMode::Disabled => {
                return Err(SourceError::permanent("torrent support is disabled"));
            }
            TorrentMode::Existing => {
                let key = self
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("RETROFETCH_QBITTORRENT_API_KEY").ok())
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| {
                        SourceError::permanent(
                            "existing qBittorrent mode needs RETROFETCH_QBITTORRENT_API_KEY",
                        )
                    })?;
                let client = QbittorrentClient::new(&self.config.qbittorrent_url, &key)?;
                client.assert_ready().await?;
                let prefs = client.preferences().await?;
                if !preferences_are_managed_safe(&prefs) {
                    return Err(SourceError::permanent(
                        "existing qBittorrent must require auth, bind WebUI to loopback, \
                         and disable UPnP; use managed mode instead",
                    ));
                }
                rt.client = Some(client.clone());
                return Ok(client);
            }
            TorrentMode::Managed => {}
        }

        let paths = managed_paths(None)?;
        let consent = paths.root.join(SETUP_MARKER);
        if consent.exists()
            && let Some(reattached) = self.reattach_managed(&paths, &mut rt).await?
        {
            return Ok(reattached);
        }

        let mut executable = discover_qbittorrent(self.config.qbittorrent_path.as_deref())?;
        if executable.is_none() || !consent.exists() {
            self.check_stopped("torrent setup cancelled")?;
            if rt.setup_decision == Some(false) {
                return Err(SourceError::permanent("qBittorrent setup was declined"));
            }
            let callback = self.setup_callback.as_ref().ok_or_else(|| {
                SourceError::permanent(
                    "qBittorrent setup is required; use the Retrofetch TUI once or --no-torrent",
                )
            })?;
            let decision = callback();
            rt.setup_decision = Some(decision);
            self.check_stopped("torrent setup cancelled")?;
            if !decision {
                return Err(SourceError::permanent("qBittorrent setup was declined"));
            }
            executable = discover_qbittorrent(self.config.qbittorrent_path.as_deref())?;
            if executable.is_none() {
                return Err(SourceError::unavailable(
                    "qBittorrent setup completed but the program was not found",
                ));
            }
            fs::create_dir_all(&paths.root).map_err(|err| {
                SourceError::unavailable(format!("failed to create managed directory: {err}"))
            })?;
            atomic_write_text(
                &consent,
                "P2P and qBittorrent legal notice accepted\n",
                true,
            )
            .map_err(|err| {
                SourceError::unavailable(format!("failed to write consent marker: {err}"))
            })?;
        }
        let executable = executable.expect("checked Some above");

        let runtime_record = paths.root.join(RUNTIME_RECORD);
        let mut last_error: Option<String> = None;
        for _ in 0..3 {
            self.check_stopped("torrent setup cancelled")?;
            let api_key = generate_api_key();
            let port = free_loopback_port()?;
            write_runtime_record(
                &runtime_record,
                &ManagedRuntimeRecord {
                    api_key: api_key.clone(),
                    port,
                    executable: executable.clone(),
                    pid: None,
                    launch_time: None,
                },
            )?;
            let mut managed = match start_managed(
                &executable,
                &paths,
                &api_key,
                port,
                true,
                Duration::from_secs(20),
                self.stop_token.as_ref(),
            )
            .await
            {
                Ok(m) => m,
                Err(err) if err.is_unavailable() => {
                    last_error = Some(err.to_string());
                    let _ = fs::remove_file(&runtime_record);
                    continue;
                }
                Err(err) => {
                    let _ = fs::remove_file(&runtime_record);
                    return Err(err.into());
                }
            };

            let launch_time = match managed.client.process_launch_time().await {
                Ok(t) => t,
                Err(err) if err.is_unavailable() => {
                    managed.shutdown(Duration::from_secs(5)).await;
                    last_error = Some(err.to_string());
                    let _ = fs::remove_file(&runtime_record);
                    continue;
                }
                Err(err) => {
                    managed.shutdown(Duration::from_secs(5)).await;
                    let _ = fs::remove_file(&runtime_record);
                    return Err(err.into());
                }
            };
            if let Err(err) = write_runtime_record(
                &runtime_record,
                &ManagedRuntimeRecord {
                    api_key: api_key.clone(),
                    port,
                    executable: executable.clone(),
                    pid: managed.pid(),
                    launch_time: Some(launch_time),
                },
            ) {
                managed.shutdown(Duration::from_secs(5)).await;
                let _ = fs::remove_file(&runtime_record);
                return Err(err);
            }
            let prefs = match managed.client.preferences().await {
                Ok(p) => p,
                Err(err) if err.is_unavailable() => {
                    managed.shutdown(Duration::from_secs(5)).await;
                    last_error = Some(err.to_string());
                    let _ = fs::remove_file(&runtime_record);
                    continue;
                }
                Err(err) => {
                    managed.shutdown(Duration::from_secs(5)).await;
                    let _ = fs::remove_file(&runtime_record);
                    return Err(err.into());
                }
            };
            if !preferences_are_managed_safe(&prefs) {
                managed.shutdown(Duration::from_secs(5)).await;
                let _ = fs::remove_file(&runtime_record);
                return Err(SourceError::permanent(
                    "managed qBittorrent did not apply its safe local profile",
                ));
            }
            let client = managed.client.clone();
            rt.managed = Some(managed);
            rt.runtime_record = Some(runtime_record);
            rt.client = Some(client.clone());
            return Ok(client);
        }

        Err(SourceError::unavailable(format!(
            "managed qBittorrent failed to start: {}",
            last_error.unwrap_or_else(|| "unknown error".into())
        )))
    }

    fn ownership_tag(
        state: &Arc<StdMutex<State>>,
        item_ids: &HashSet<String>,
        infohash: &str,
    ) -> SourceResult<String> {
        let tags: HashSet<String> = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .games
                .iter()
                .filter(|entry| {
                    entry
                        .item_id
                        .as_deref()
                        .is_some_and(|id| item_ids.contains(id))
                        && entry.infohash.as_deref() == Some(infohash)
                })
                .filter_map(|entry| entry.tag.as_deref().filter(|t| !t.is_empty()))
                .map(str::to_string)
                .collect()
        };
        if tags.len() > 1 {
            return Err(SourceError::permanent(
                "torrent items have conflicting ownership identities",
            ));
        }
        if let Some(existing) = tags.into_iter().next() {
            return Ok(existing);
        }
        Ok(format!("retrofetch-{}-{}", &infohash[..12], random_hex(6)))
    }

    fn candidate_fields(candidate: &DownloadCandidate) -> SourceResult<ParsedCandidateFields> {
        let extra = &candidate.extra;
        let url = extra
            .get("torrent_url")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let infohash = extra
            .get("torrent_infohash")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let internal_path = extra
            .get("torrent_internal_path")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let file_index = extra
            .get("torrent_file_index")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok());
        let torrent_name = extra
            .get("torrent_name")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let torrent_bytes = if let Some(val) = extra.get("torrent_bytes_hex") {
            let s = val.as_str().ok_or_else(|| {
                SourceError::permanent("torrent candidate metadata bytes are invalid")
            })?;
            let decoded = hex::decode(s).map_err(|_| {
                SourceError::permanent("torrent candidate metadata bytes are invalid")
            })?;
            if decoded.is_empty() || decoded.len() > MAX_METADATA_BYTES {
                return Err(SourceError::permanent(
                    "torrent candidate metadata bytes are invalid",
                ));
            }
            Some(decoded)
        } else if let Some(val) = extra.get("torrent_bytes") {
            let arr = val.as_array().ok_or_else(|| {
                SourceError::permanent("torrent candidate metadata bytes are invalid")
            })?;
            if arr.is_empty() || arr.len() > MAX_METADATA_BYTES {
                return Err(SourceError::permanent(
                    "torrent candidate metadata bytes are invalid",
                ));
            }
            let mut decoded = Vec::with_capacity(arr.len());
            for item in arr {
                let b = item
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| {
                        SourceError::permanent("torrent candidate metadata bytes are invalid")
                    })?;
                decoded.push(b);
            }
            Some(decoded)
        } else {
            None
        };

        let (Some(url), Some(infohash), Some(internal_path), Some(file_index), Some(torrent_name)) =
            (url, infohash, internal_path, file_index, torrent_name)
        else {
            return Err(SourceError::permanent(
                "torrent candidate metadata is incomplete",
            ));
        };
        if !INFOHASH_RE.is_match(&infohash) {
            return Err(SourceError::permanent(
                "torrent candidate metadata is incomplete",
            ));
        }
        Ok(ParsedCandidateFields {
            url,
            infohash,
            internal_path,
            file_index,
            torrent_name,
            torrent_bytes,
        })
    }

    /// Translate a BEP-3 multi-file path to qBittorrent's rooted file name.
    pub fn qbittorrent_file_path(torrent_name: &str, internal_path: &str) -> String {
        let prefix = format!("{torrent_name}/");
        if internal_path.starts_with(&prefix) {
            internal_path.to_string()
        } else {
            format!("{prefix}{internal_path}")
        }
    }

    fn emit_stage(
        event_bus: Option<&EventBus>,
        game_title: &str,
        item_id: &str,
        stage: &str,
        detail: Option<String>,
    ) {
        if let Some(bus) = event_bus {
            bus.emit(DownloadEvent::GameStage {
                game: game_title.to_string(),
                stage: stage.to_string(),
                detail,
                item_id: Some(item_id.to_string()),
            });
        }
    }

    async fn fetch_or_parse_metadata(
        &self,
        client: &QbittorrentClient,
        url: &str,
        content: Option<&[u8]>,
    ) -> SourceResult<TorrentMetadata> {
        if let Some(bytes) = content {
            return client
                .parse_metadata(bytes, "collection.torrent")
                .await
                .map_err(SourceError::from);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let metadata = client.fetch_metadata(url).await?;
            if !metadata.pending {
                return Ok(metadata);
            }
            if Instant::now() >= deadline {
                return Err(SourceError::unavailable(
                    "qBittorrent metadata lookup timed out",
                ));
            }
            self.sleep_or_cancel(
                self.poll_interval,
                "cancelled while reading torrent metadata",
            )
            .await?;
        }
    }

    fn owned_job<'a>(
        jobs: &'a [serde_json::Map<String, serde_json::Value>],
        infohash: &str,
        tag: &str,
        stage_root: &Path,
    ) -> SourceResult<Option<&'a serde_json::Map<String, serde_json::Value>>> {
        if jobs.is_empty() {
            return Ok(None);
        }
        if jobs.len() != 1 {
            return Err(SourceError::permanent(
                "qBittorrent returned duplicate jobs for one infohash",
            ));
        }
        let job = &jobs[0];
        let hash = job
            .get("hash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if hash != infohash {
            return Err(SourceError::permanent("qBittorrent job identity changed"));
        }
        if !job_tags(job).contains(tag) {
            return Err(SourceError::permanent(
                "the same torrent already exists but is not owned by Retrofetch",
            ));
        }
        let save_raw = job.get("save_path").and_then(|v| v.as_str()).unwrap_or("");
        let save_path = normalize_nonexistent_path(Path::new(save_raw));
        let expected_stage = normalize_nonexistent_path(stage_root);
        if save_path != expected_stage {
            return Err(SourceError::permanent(
                "qBittorrent job save path is outside Retrofetch staging",
            ));
        }
        Ok(Some(job))
    }

    fn selected_file<'a>(
        files: &'a [&'a serde_json::Map<String, serde_json::Value>],
        index: usize,
        path: &str,
        size: u64,
    ) -> SourceResult<&'a serde_json::Map<String, serde_json::Value>> {
        let matches: Vec<_> = files
            .iter()
            .copied()
            .filter(|entry| {
                entry
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|i| i == index as u64)
            })
            .collect();
        if matches.len() != 1 {
            return Err(SourceError::permanent(
                "selected qBittorrent file index changed",
            ));
        }
        let selected = matches[0];
        let name = selected.get("name").and_then(|v| v.as_str());
        let file_size = selected.get("size").and_then(|v| v.as_u64());
        if name != Some(path) || file_size != Some(size) {
            return Err(SourceError::permanent(
                "selected qBittorrent file metadata changed",
            ));
        }
        Ok(selected)
    }

    fn staged_file(
        job: &serde_json::Map<String, serde_json::Value>,
        stage_root: &Path,
        torrent_name: &str,
        internal_path: &str,
    ) -> SourceResult<PathBuf> {
        let root = fs::canonicalize(stage_root).map_err(|_| {
            SourceError::unavailable("qBittorrent completed but staging root was not found")
        })?;
        let content_path = job
            .get("content_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut candidates = Vec::with_capacity(3);
        if let Some(content) = content_path {
            candidates.push(content.join(internal_path));
        }
        candidates.push(stage_root.join(torrent_name).join(internal_path));
        candidates.push(stage_root.join(internal_path));

        for candidate in candidates {
            if !is_regular_non_symlink(&candidate) {
                continue;
            }
            if let Ok(resolved) = fs::canonicalize(&candidate)
                && resolved.starts_with(&root)
                && resolved.is_file()
            {
                return Ok(resolved);
            }
        }
        Err(SourceError::unavailable(
            "qBittorrent completed but the selected file was not found",
        ))
    }

    fn existing_selected_bytes(
        stage_root: &Path,
        torrent_name: &str,
        internal_path: &str,
        expected_size: u64,
    ) -> u64 {
        let Ok(root) = fs::canonicalize(stage_root) else {
            return 0;
        };
        let candidates = [
            stage_root.join(torrent_name).join(internal_path),
            stage_root.join(internal_path),
        ];
        for candidate in candidates {
            if !is_regular_non_symlink(&candidate) {
                continue;
            }
            let Ok(resolved) = fs::canonicalize(&candidate) else {
                continue;
            };
            if !resolved.starts_with(&root) || !resolved.is_file() {
                continue;
            }
            if let Ok(meta) = fs::metadata(&resolved) {
                return expected_size.min(meta.len());
            }
        }
        0
    }

    async fn wait_stopped(
        client: &QbittorrentClient,
        infohash: &str,
        timeout: Duration,
    ) -> SourceResult<()> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let jobs = client.info(Some(infohash), None).await?;
            if jobs.is_empty()
                || jobs[0]
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .starts_with("stopped")
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(SourceError::unavailable(
            "qBittorrent did not acknowledge stop in time",
        ))
    }

    /// Transfer a single torrent candidate into staging and return `(staged_path, staging_root)`.
    pub async fn transfer(
        &self,
        candidate: &DownloadCandidate,
        target_dir: &Path,
        game_title: &str,
        item_id: &str,
        state: &Arc<StdMutex<State>>,
        event_bus: Option<&EventBus>,
    ) -> SourceResult<(PathBuf, PathBuf)> {
        let item = TorrentBatchItem {
            candidate: candidate.clone(),
            target_dir: target_dir.to_path_buf(),
            game_title: game_title.to_string(),
            item_id: item_id.to_string(),
        };
        let mut results = self.transfer_many(&[item], state, event_bus).await;
        let res = results.remove(item_id).unwrap_or_else(|| {
            Err(SourceError::unavailable(
                "torrent transfer returned no outcome",
            ))
        })?;
        Ok((res.staged_path, res.staging_root))
    }

    /// Transfer a batch of items sharing one exact torrent collection and target directory.
    pub async fn transfer_many(
        &self,
        items: &[TorrentBatchItem],
        state: &Arc<StdMutex<State>>,
        event_bus: Option<&EventBus>,
    ) -> HashMap<String, SourceResult<PreparedTorrent>> {
        let mut results: HashMap<String, SourceResult<PreparedTorrent>> = HashMap::new();
        if items.is_empty() {
            return results;
        }

        let mut seen_ids = HashSet::with_capacity(items.len());
        for item in items {
            if !seen_ids.insert(item.item_id.as_str()) {
                for dup_item in items {
                    results.insert(
                        dup_item.item_id.clone(),
                        Err(SourceError::permanent(
                            "torrent batch item IDs must be unique",
                        )),
                    );
                }
                return results;
            }
        }

        let mut parsed: Vec<(TorrentBatchItem, ParsedCandidateFields)> = Vec::new();
        for item in items {
            match Self::candidate_fields(&item.candidate) {
                Ok(fields) => parsed.push((item.clone(), fields)),
                Err(err) => {
                    results.insert(item.item_id.clone(), Err(err));
                }
            }
        }
        if parsed.is_empty() {
            return results;
        }

        parsed.sort_by(|a, b| a.0.item_id.cmp(&b.0.item_id));
        let infohash = parsed[0].1.infohash.clone();
        let target_root = normalize_nonexistent_path(&parsed[0].0.target_dir);

        let mut eligible: Vec<(TorrentBatchItem, ParsedCandidateFields)> = Vec::new();
        for entry in parsed {
            let item_target = normalize_nonexistent_path(&entry.0.target_dir);
            if entry.1.infohash != infohash || item_target != target_root {
                results.insert(
                    entry.0.item_id.clone(),
                    Err(SourceError::permanent(
                        "torrent batch candidates do not share one exact collection",
                    )),
                );
                continue;
            }
            eligible.push(entry);
        }
        if eligible.is_empty() {
            return results;
        }

        let url = eligible
            .iter()
            .map(|(_, f)| f.url.as_str())
            .min()
            .unwrap()
            .to_string();
        let torrent_bytes = eligible
            .iter()
            .find_map(|(_, f)| f.torrent_bytes.as_deref().map(|b| b.to_vec()));

        let mut active_ids: Vec<String> = eligible.iter().map(|(i, _)| i.item_id.clone()).collect();
        let item_titles: HashMap<String, String> = eligible
            .iter()
            .map(|(i, _)| (i.item_id.clone(), i.game_title.clone()))
            .collect();

        let outcome: SourceResult<HashMap<String, PreparedTorrent>> = async {
            self.check_stopped("torrent setup cancelled")?;
            let hash_lock = self.lock_for(&infohash).await;
            let _lock_guard = hash_lock.lock().await;
            self.check_stopped("torrent setup cancelled")?;
            let client = self.ensure_client().await?;
            self.check_stopped("torrent setup cancelled")?;

            for (item, _) in &eligible {
                Self::emit_stage(
                    event_bus,
                    &item.game_title,
                    &item.item_id,
                    "Reading metadata",
                    None,
                );
            }
            let metadata = self
                .fetch_or_parse_metadata(&client, &url, torrent_bytes.as_deref())
                .await?;
            self.check_stopped("torrent setup cancelled")?;

            if metadata.infohash_v1.as_deref() != Some(infohash.as_str()) {
                return Err(SourceError::permanent(
                    "qBittorrent torrent infohash does not match MiNERVA",
                ));
            }
            let job_id = metadata.torrent_id.clone().ok_or_else(|| {
                SourceError::permanent("qBittorrent torrent metadata has no cache identity")
            })?;
            let torrent_name = metadata.name.clone().ok_or_else(|| {
                SourceError::permanent("qBittorrent torrent metadata has no name")
            })?;

            let mut sorted_indexes: Vec<usize> = metadata.files.iter().map(|f| f.index).collect();
            sorted_indexes.sort_unstable();
            let expected_indexes: Vec<usize> = (0..metadata.files.len()).collect();
            if sorted_indexes != expected_indexes {
                return Err(SourceError::permanent(
                    "qBittorrent returned non-contiguous file indexes",
                ));
            }

            let files_by_index: HashMap<usize, &crate::qbittorrent::TorrentMetadataFile> =
                metadata.files.iter().map(|f| (f.index, f)).collect();
            let mut casefold_counts: HashMap<String, usize> = HashMap::new();
            for entry in &metadata.files {
                *casefold_counts
                    .entry(entry.path.to_lowercase())
                    .or_insert(0) += 1;
            }

            let mut selections: HashMap<String, SelectedItem> = HashMap::new();
            for (item, fields) in eligible {
                if fields.torrent_name != torrent_name {
                    results.insert(
                        item.item_id.clone(),
                        Err(SourceError::permanent(
                            "qBittorrent torrent name does not match MiNERVA",
                        )),
                    );
                    continue;
                }
                let qbt_path = Self::qbittorrent_file_path(&torrent_name, &fields.internal_path);
                let Some(selected) = files_by_index.get(&fields.file_index).copied() else {
                    results.insert(
                        item.item_id.clone(),
                        Err(SourceError::permanent(
                            "requested game is not the exact torrent file",
                        )),
                    );
                    continue;
                };
                if selected.path != qbt_path
                    || casefold_counts.get(&qbt_path.to_lowercase()).copied() != Some(1)
                {
                    results.insert(
                        item.item_id.clone(),
                        Err(SourceError::permanent(
                            "requested game is not the exact torrent file",
                        )),
                    );
                    continue;
                }
                if let Some(expected_size) = item.candidate.expected_size
                    && selected.length != expected_size
                {
                    results.insert(
                        item.item_id.clone(),
                        Err(SourceError::permanent(
                            "torrent file size changed since resolution",
                        )),
                    );
                    continue;
                }
                if let Some(max_gb) = self.config.max_game_size_gb {
                    let max_bytes = (max_gb * (1024_f64 * 1024_f64 * 1024_f64)) as u64;
                    if selected.length > max_bytes {
                        results.insert(
                            item.item_id.clone(),
                            Err(SourceError::permanent(
                                "selected torrent file exceeds max_game_size_gb",
                            )),
                        );
                        continue;
                    }
                }
                let item_id = item.item_id.clone();
                selections.insert(
                    item_id,
                    SelectedItem {
                        item,
                        internal_path: fields.internal_path,
                        qbittorrent_path: qbt_path,
                        file_index: fields.file_index,
                        length: selected.length,
                    },
                );
            }

            let mut ids_by_index: HashMap<usize, Vec<String>> = HashMap::new();
            for (item_id, sel) in &selections {
                ids_by_index
                    .entry(sel.file_index)
                    .or_default()
                    .push(item_id.clone());
            }
            for dup_ids in ids_by_index.values() {
                if dup_ids.len() < 2 {
                    continue;
                }
                for item_id in dup_ids {
                    results.insert(
                        item_id.clone(),
                        Err(SourceError::permanent(
                            "multiple logical items select the same torrent file",
                        )),
                    );
                    selections.remove(item_id);
                }
            }
            if selections.is_empty() {
                return Ok(HashMap::new());
            }
            active_ids = selections.keys().cloned().collect();

            let raw_stage_root = target_root.join(".retrofetch-staging").join(&infohash);
            fs::create_dir_all(&raw_stage_root).map_err(|err| {
                SourceError::unavailable(format!("failed to create staging directory: {err}"))
            })?;
            let stage_root = fs::canonicalize(&raw_stage_root).unwrap_or(raw_stage_root);

            let required_bytes: u64 = selections
                .values()
                .map(|sel| {
                    let existing = Self::existing_selected_bytes(
                        &stage_root,
                        &torrent_name,
                        &sel.internal_path,
                        sel.length,
                    );
                    sel.length.saturating_sub(existing)
                })
                .sum();
            let free_space = self
                .free_space_override
                .or_else(|| available_disk_bytes(&stage_root));
            if let Some(free) = free_space
                && free < required_bytes.saturating_add(FREE_SPACE_MARGIN_BYTES)
            {
                return Err(SourceError::permanent(
                    "insufficient free space for selected torrent files",
                ));
            }

            let selection_ids: HashSet<String> = selections.keys().cloned().collect();
            let tag = Self::ownership_tag(state, &selection_ids, &infohash)?;
            let selected_indexes: HashSet<usize> =
                selections.values().map(|s| s.file_index).collect();
            let mut selected_indexes_sorted: Vec<usize> =
                selected_indexes.iter().copied().collect();
            selected_indexes_sorted.sort_unstable();
            let priorities: Vec<u8> = (0..metadata.files.len())
                .map(|idx| {
                    if selected_indexes.contains(&idx) {
                        1
                    } else {
                        0
                    }
                })
                .collect();

            for sel in selections.values() {
                let final_path = sel
                    .item
                    .target_dir
                    .join(&sel.item.candidate.filename)
                    .to_string_lossy()
                    .into_owned();
                let stage_str = stage_root.to_string_lossy().into_owned();
                let provider = sel.item.candidate.source.clone();
                let infohash_c = infohash.clone();
                let tag_c = tag.clone();
                let file_idx = sel.file_index as i64;
                let internal_c = sel.internal_path.clone();
                let len = sel.length;
                update_item_state(
                    state,
                    &sel.item.game_title,
                    &sel.item.item_id,
                    None,
                    |entry| {
                        entry.status = GameStatus::Pending;
                        entry.provider = Some(provider);
                        entry.infohash = Some(infohash_c);
                        entry.tag = Some(tag_c);
                        entry.selected_file_ids = vec![file_idx];
                        entry.selected_paths = vec![internal_c];
                        entry.staging_path = Some(stage_str);
                        entry.final_path = Some(final_path);
                        entry.selected_bytes = Some(len);
                        entry.completed_bytes = 0;
                        entry.phase = Some(TransferPhase::Planned);
                        entry.outcome = None;
                        entry.verification = None;
                    },
                );
            }
            let _ = persist_state(state, &self.config.roms_root);

            let initial_jobs = client.info(Some(&job_id), None).await?;
            let existing_job =
                Self::owned_job(&initial_jobs, &job_id, &tag, &stage_root)?.is_some();
            if !existing_job {
                self.check_stopped("torrent setup cancelled")?;
                let add_source = if torrent_bytes.is_some() {
                    job_id.as_str()
                } else {
                    url.as_str()
                };
                let added = client
                    .add(add_source, &priorities, &stage_root, &tag, true)
                    .await?;
                if added.failure_count > 0 || !added.torrent_ids.iter().any(|id| id == &job_id) {
                    return Err(SourceError::unavailable(
                        "qBittorrent refused the exact torrent job",
                    ));
                }
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut attached = false;
                while Instant::now() < deadline {
                    let jobs = client.info(Some(&job_id), None).await?;
                    if Self::owned_job(&jobs, &job_id, &tag, &stage_root)?.is_some() {
                        attached = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if !attached {
                    return Err(SourceError::unavailable(
                        "qBittorrent did not attach the added torrent",
                    ));
                }
            }

            client.stop(&[job_id.as_str()]).await?;
            Self::wait_stopped(&client, &job_id, Duration::from_secs(2)).await?;
            if existing_job {
                let all_indexes: Vec<usize> = (0..priorities.len()).collect();
                for chunk in all_indexes.chunks(500) {
                    client.set_file_priority(&job_id, chunk, 0).await?;
                }
                client
                    .set_file_priority(&job_id, &selected_indexes_sorted, 1)
                    .await?;
            }

            let files = client.files(&job_id, None).await?;
            let mut qbt_files_by_index: HashMap<
                usize,
                Vec<&serde_json::Map<String, serde_json::Value>>,
            > = HashMap::new();
            for entry in &files {
                if let Some(idx) = entry
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| usize::try_from(n).ok())
                {
                    qbt_files_by_index.entry(idx).or_default().push(entry);
                }
            }
            for sel in selections.values() {
                let matches = qbt_files_by_index
                    .get(&sel.file_index)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Self::selected_file(matches, sel.file_index, &sel.qbittorrent_path, sel.length)?;
            }
            for entry in &files {
                let idx = entry
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| usize::try_from(n).ok());
                let expected_prio: u64 = if idx.is_some_and(|i| selected_indexes.contains(&i)) {
                    1
                } else {
                    0
                };
                if entry.get("priority").and_then(|v| v.as_u64()) != Some(expected_prio) {
                    return Err(SourceError::permanent(
                        "qBittorrent did not apply the exact file priority vector",
                    ));
                }
            }

            for sel in selections.values() {
                update_item_state(
                    state,
                    &sel.item.game_title,
                    &sel.item.item_id,
                    None,
                    |entry| {
                        entry.phase = Some(TransferPhase::Attached);
                    },
                );
                Self::emit_stage(
                    event_bus,
                    &sel.item.game_title,
                    &sel.item.item_id,
                    "Starting torrent",
                    None,
                );
            }
            let _ = persist_state(state, &self.config.roms_root);

            {
                let mut act = self.active.lock().unwrap_or_else(|e| e.into_inner());
                act.insert(job_id.clone());
            }

            let mut safe_to_release = false;
            let mut progress_dirty = false;

            let transfer_result: SourceResult<HashMap<String, PreparedTorrent>> = async {
                client
                    .set_share_limits(&[job_id.as_str()], 0.0, 0, 0)
                    .await?;
                let limited_jobs = client.info(Some(&job_id), None).await?;
                let limited_job = Self::owned_job(&limited_jobs, &job_id, &tag, &stage_root)?
                    .ok_or_else(|| {
                        SourceError::permanent("qBittorrent did not apply zero share limits")
                    })?;
                let zero_limits_ok = [
                    "ratio_limit",
                    "seeding_time_limit",
                    "inactive_seeding_time_limit",
                ]
                .iter()
                .all(|key| {
                    limited_job
                        .get(*key)
                        .and_then(|v| v.as_f64())
                        .is_some_and(|n| n == 0.0)
                });
                if !zero_limits_ok {
                    return Err(SourceError::permanent(
                        "qBittorrent did not apply zero share limits",
                    ));
                }
                let action = limited_job
                    .get("share_limit_action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !action.eq_ignore_ascii_case("stop") {
                    return Err(SourceError::permanent(
                        "qBittorrent did not apply the stop share-limit action",
                    ));
                }

                if self
                    .stop_token
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    client.stop(&[job_id.as_str()]).await?;
                    Self::wait_stopped(&client, &job_id, Duration::from_secs(2)).await?;
                    safe_to_release = true;
                    return Err(SourceError::cancelled("torrent stopped before starting"));
                }

                client.start(&[job_id.as_str()]).await?;
                for sel in selections.values() {
                    update_item_state(
                        state,
                        &sel.item.game_title,
                        &sel.item.item_id,
                        None,
                        |entry| {
                            entry.phase = Some(TransferPhase::Downloading);
                        },
                    );
                }
                let _ = persist_state(state, &self.config.roms_root);

                let mut stage_reported = false;
                let mut stopped_polls = 0usize;
                let mut last_saved_bytes: HashMap<String, u64> = HashMap::new();
                let mut last_progress_persist: Option<Instant> = None;

                loop {
                    if self
                        .stop_token
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        let _ = client.stop(&[job_id.as_str()]).await;
                        for sel in selections.values() {
                            update_item_state(
                                state,
                                &sel.item.game_title,
                                &sel.item.item_id,
                                None,
                                |entry| {
                                    entry.status = GameStatus::Cancelled;
                                    entry.phase = Some(TransferPhase::Terminal);
                                    entry.outcome = Some(TerminalOutcome::Cancelled);
                                    entry.verification = Some(VerificationStatus::NotApplicable);
                                },
                            );
                        }
                        let _ = persist_state(state, &self.config.roms_root);
                        progress_dirty = false;
                        if Self::wait_stopped(&client, &job_id, Duration::from_secs(2))
                            .await
                            .is_ok()
                        {
                            safe_to_release = true;
                            return Err(SourceError::cancelled("torrent stopped; rerun to resume"));
                        }
                        return Err(SourceError::cancelled(
                            "torrent stop requested; shutdown will retry",
                        ));
                    }

                    let current_jobs = client.info(Some(&job_id), None).await?;
                    let job = Self::owned_job(&current_jobs, &job_id, &tag, &stage_root)?
                        .ok_or_else(|| {
                            SourceError::unavailable("qBittorrent torrent job disappeared")
                        })?;
                    let current_files = client
                        .files(&job_id, Some(&selected_indexes_sorted))
                        .await?;
                    let speed_bps = job
                        .get("dlspeed")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        .max(0) as u64;
                    let raw_eta =
                        job.get("eta").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
                    let eta_seconds = if raw_eta >= 8_640_000 { 0 } else { raw_eta };
                    let seeds = job
                        .get("num_seeds")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        .max(0) as u32;
                    let leechs = job
                        .get("num_leechs")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        .max(0) as u32;
                    let peers = seeds.saturating_add(leechs);

                    let mut current_by_index: HashMap<
                        usize,
                        Vec<&serde_json::Map<String, serde_json::Value>>,
                    > = HashMap::new();
                    for entry in &current_files {
                        if let Some(idx) = entry
                            .get("index")
                            .and_then(|v| v.as_u64())
                            .and_then(|n| usize::try_from(n).ok())
                        {
                            current_by_index.entry(idx).or_default().push(entry);
                        }
                    }

                    let mut complete = true;
                    let mut progress_changed = false;
                    for sel in selections.values() {
                        let matches = current_by_index
                            .get(&sel.file_index)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let current = Self::selected_file(
                            matches,
                            sel.file_index,
                            &sel.qbittorrent_path,
                            sel.length,
                        )?;
                        let progress = current
                            .get("progress")
                            .and_then(|v| v.as_f64())
                            .ok_or_else(|| {
                                SourceError::permanent("qBittorrent returned invalid file progress")
                            })?;
                        let downloaded = ((sel.length as f64) * progress.clamp(0.0, 1.0)) as u64;
                        let downloaded = downloaded.min(sel.length);
                        complete = complete && downloaded >= sel.length;
                        if last_saved_bytes.get(&sel.item.item_id).copied() != Some(downloaded) {
                            last_saved_bytes.insert(sel.item.item_id.clone(), downloaded);
                            progress_changed = true;
                            progress_dirty = true;
                            update_item_state(
                                state,
                                &sel.item.game_title,
                                &sel.item.item_id,
                                None,
                                |entry| {
                                    entry.completed_bytes = downloaded;
                                },
                            );
                        }
                        if let Some(bus) = event_bus {
                            bus.emit(DownloadEvent::GameBytes {
                                game: sel.item.game_title.clone(),
                                downloaded,
                                total: sel.length,
                                item_id: Some(sel.item.item_id.clone()),
                                speed_bps: if selections.len() == 1 {
                                    Some(speed_bps)
                                } else {
                                    None
                                },
                                eta_seconds: if eta_seconds > 0 {
                                    Some(eta_seconds)
                                } else {
                                    None
                                },
                                seeds: Some(seeds),
                                peers: Some(peers),
                            });
                        }
                    }

                    if progress_changed {
                        let now = Instant::now();
                        let due = last_progress_persist.is_none_or(|prev| {
                            now.duration_since(prev) >= PROGRESS_PERSIST_INTERVAL
                        });
                        if complete || due {
                            let _ = persist_state(state, &self.config.roms_root);
                            progress_dirty = false;
                            last_progress_persist = Some(now);
                        }
                    }
                    if complete {
                        break;
                    }

                    let state_folded = job
                        .get("state")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if matches!(state_folded.as_str(), "error" | "missingfiles" | "unknown") {
                        return Err(SourceError::unavailable(
                            "qBittorrent reported a torrent error",
                        ));
                    }
                    if state_folded.starts_with("stopped") {
                        stopped_polls += 1;
                        if stopped_polls >= 5 {
                            return Err(SourceError::unavailable(
                                "qBittorrent stopped before the selected files completed",
                            ));
                        }
                    } else {
                        stopped_polls = 0;
                    }

                    if !stage_reported {
                        let waiting = speed_bps == 0;
                        let stage = if waiting {
                            "Waiting for peers"
                        } else {
                            "Downloading"
                        };
                        let detail = if waiting {
                            Some(format!("seeds: {seeds}"))
                        } else {
                            None
                        };
                        for sel in selections.values() {
                            Self::emit_stage(
                                event_bus,
                                &sel.item.game_title,
                                &sel.item.item_id,
                                stage,
                                detail.clone(),
                            );
                        }
                        stage_reported = true;
                    }

                    if let Some(token) = &self.stop_token {
                        tokio::select! {
                            _ = token.cancelled() => {}
                            _ = tokio::time::sleep(self.poll_interval) => {}
                        }
                    } else {
                        tokio::time::sleep(self.poll_interval).await;
                    }
                }

                for sel in selections.values() {
                    Self::emit_stage(
                        event_bus,
                        &sel.item.game_title,
                        &sel.item.item_id,
                        "Finalizing",
                        None,
                    );
                }
                client.stop(&[job_id.as_str()]).await?;
                Self::wait_stopped(&client, &job_id, Duration::from_secs(5)).await?;
                let final_jobs = client.info(Some(&job_id), None).await?;
                let final_job = Self::owned_job(&final_jobs, &job_id, &tag, &stage_root)?
                    .ok_or_else(|| {
                        SourceError::unavailable("qBittorrent job disappeared before finalization")
                    })?;

                let mut prepared: HashMap<String, PreparedTorrent> = HashMap::new();
                let mut staged_paths: HashSet<PathBuf> = HashSet::new();
                for (item_id, sel) in &selections {
                    let staged = Self::staged_file(
                        final_job,
                        &stage_root,
                        &torrent_name,
                        &sel.internal_path,
                    )?;
                    let resolved = fs::canonicalize(&staged).unwrap_or_else(|_| staged.clone());
                    if !staged_paths.insert(resolved) {
                        return Err(SourceError::permanent(
                            "torrent batch resolved multiple items to one file",
                        ));
                    }
                    prepared.insert(
                        item_id.clone(),
                        PreparedTorrent {
                            staged_path: staged,
                            staging_root: stage_root.clone(),
                        },
                    );
                }

                client.delete(&[job_id.as_str()]).await?;
                let detach_deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < detach_deadline {
                    if client.info(Some(&job_id), None).await?.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if !client.info(Some(&job_id), None).await?.is_empty() {
                    return Err(SourceError::unavailable(
                        "qBittorrent job did not detach cleanly",
                    ));
                }

                for sel in selections.values() {
                    update_item_state(
                        state,
                        &sel.item.game_title,
                        &sel.item.item_id,
                        None,
                        |entry| {
                            entry.phase = Some(TransferPhase::Finalizing);
                        },
                    );
                }
                let _ = persist_state(state, &self.config.roms_root);
                progress_dirty = false;
                safe_to_release = true;
                Ok(prepared)
            }
            .await;

            if let Err(err) = &transfer_result
                && !err.cancelled
            {
                if progress_dirty {
                    let _ = persist_state(state, &self.config.roms_root);
                }
                if client.stop(&[job_id.as_str()]).await.is_ok()
                    && Self::wait_stopped(&client, &job_id, Duration::from_secs(2))
                        .await
                        .is_ok()
                {
                    safe_to_release = true;
                }
            }
            if safe_to_release {
                let mut act = self.active.lock().unwrap_or_else(|e| e.into_inner());
                act.remove(&job_id);
            }

            transfer_result
        }
        .await;

        match outcome {
            Ok(prepared) => {
                for (id, prep) in prepared {
                    results.insert(id, Ok(prep));
                }
            }
            Err(err) => {
                if err.cancelled {
                    for id in &active_ids {
                        if let Some(title) = item_titles.get(id) {
                            update_item_state(state, title, id, None, |entry| {
                                if !matches!(
                                    entry.status,
                                    GameStatus::Acquired | GameStatus::Unverified
                                ) {
                                    entry.status = GameStatus::Cancelled;
                                    entry.phase = Some(TransferPhase::Terminal);
                                    entry.outcome = Some(TerminalOutcome::Cancelled);
                                    entry.verification = Some(VerificationStatus::NotApplicable);
                                }
                            });
                        }
                    }
                    let _ = persist_state(state, &self.config.roms_root);
                }
                for id in active_ids {
                    results.entry(id).or_insert_with(|| Err(err.clone()));
                }
            }
        }
        results
    }

    /// Stop active Retrofetch-owned jobs and shut down any managed/reattached qBittorrent process.
    pub async fn close(&self) {
        let mut rt = self.runtime.lock().await;
        if rt.closed {
            return;
        }
        rt.closed = true;

        let active_ids: Vec<String> = {
            let act = self.active.lock().unwrap_or_else(|e| e.into_inner());
            act.iter().cloned().collect()
        };
        if let Some(client) = &rt.client {
            for infohash in &active_ids {
                let _ = client.stop(&[infohash.as_str()]).await;
            }
        }

        if let Some(mut managed) = rt.managed.take() {
            managed.shutdown(Duration::from_secs(5)).await;
            if let Some(record) = rt.runtime_record.take() {
                let _ = fs::remove_file(record);
            }
        } else if let Some(mut lock) = rt.reattached_lock.take() {
            if let Some(client) = &rt.client {
                let _ = client.shutdown().await;
                if let Some(port) = rt.reattached_port.take() {
                    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            lock.release();
            if let Some(record) = rt.runtime_record.take() {
                let _ = fs::remove_file(record);
            }
        }
        rt.client = None;
    }
}

/// Downloader-compatible [`DownloadSource`] adapter around a shared [`TorrentCoordinator`].
pub struct TorrentTransferSource {
    name: String,
    coordinator: Arc<TorrentCoordinator>,
    game_title: String,
    item_id: String,
    state: Arc<StdMutex<State>>,
    prepared: Option<PreparedTorrent>,
    transfer_error: Option<SourceError>,
    event_bus: Option<EventBus>,
}

impl TorrentTransferSource {
    pub fn new(
        coordinator: Arc<TorrentCoordinator>,
        source_name: impl Into<String>,
        game_title: impl Into<String>,
        item_id: impl Into<String>,
        state: Arc<StdMutex<State>>,
    ) -> Self {
        Self {
            name: source_name.into(),
            coordinator,
            game_title: game_title.into(),
            item_id: item_id.into(),
            state,
            prepared: None,
            transfer_error: None,
            event_bus: None,
        }
    }

    pub fn with_prepared(mut self, prepared: PreparedTorrent) -> Self {
        self.prepared = Some(prepared);
        self.transfer_error = None;
        self
    }

    pub fn with_transfer_error(mut self, error: SourceError) -> Self {
        self.transfer_error = Some(error);
        self.prepared = None;
        self
    }

    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }
}

impl DownloadSource for TorrentTransferSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        _progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        Box::pin(async move {
            let target_root = normalize_nonexistent_path(dest_dir);
            let sanitized = sanitize_filename_for_dir(&candidate.filename, Some(&target_root));
            let expected_final = target_root.join(sanitized);

            let can_recover = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .games
                    .iter()
                    .find(|g| g.item_id.as_deref() == Some(self.item_id.as_str()))
                    .is_some_and(|entry| {
                        let extra_hash = candidate
                            .extra
                            .get("torrent_infohash")
                            .and_then(|v| v.as_str());
                        let extra_path = candidate
                            .extra
                            .get("torrent_internal_path")
                            .and_then(|v| v.as_str());
                        entry.phase == Some(TransferPhase::Finalizing)
                            && entry.infohash.as_deref() == extra_hash
                            && extra_path.is_some_and(|p| entry.selected_paths.as_slice() == [p])
                            && entry.final_path.as_deref().is_some_and(|fp| {
                                normalize_nonexistent_path(Path::new(fp))
                                    == normalize_nonexistent_path(&expected_final)
                            })
                            && expected_final.exists()
                    })
            };

            if can_recover {
                let recovered = validate_candidate_file(&expected_final, candidate, &self.name)?;
                let final_str = recovered.path.to_string_lossy().into_owned();
                let size = recovered.size;
                update_item_state(
                    &self.state,
                    &self.game_title,
                    &self.item_id,
                    Some(&self.coordinator.config.roms_root),
                    |entry| {
                        entry.completed_bytes = size;
                        entry.final_path = Some(final_str);
                        entry.phase = Some(TransferPhase::Finalizing);
                    },
                );
                return Ok(recovered.path);
            }

            if let Some(err) = &self.transfer_error {
                return Err(err.clone());
            }

            let bus = self.event_bus.clone().or_else(active_event_bus);
            let (staged, staging_root) = if let Some(prep) = &self.prepared {
                (prep.staged_path.clone(), prep.staging_root.clone())
            } else {
                self.coordinator
                    .transfer(
                        candidate,
                        dest_dir,
                        &self.game_title,
                        &self.item_id,
                        &self.state,
                        bus.as_ref(),
                    )
                    .await?
            };

            let finalized =
                finalize_staged_candidate(&staged, &staging_root, dest_dir, candidate, &self.name)?;
            let final_str = finalized.path.to_string_lossy().into_owned();
            let size = finalized.size;
            update_item_state(
                &self.state,
                &self.game_title,
                &self.item_id,
                Some(&self.coordinator.config.roms_root),
                |entry| {
                    entry.completed_bytes = size;
                    entry.final_path = Some(final_str);
                    entry.phase = Some(TransferPhase::Finalizing);
                },
            );
            Ok(finalized.path)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TEST_API_KEY: &str = "qbt_1234567890abcdef1234567890ab";
    const TEST_INFOHASH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[derive(Clone)]
    struct MockJob {
        hash: String,
        save_path: String,
        content_path: String,
        tags: String,
        state: String,
        ratio_limit: f64,
        seeding_time_limit: i64,
        inactive_seeding_time_limit: i64,
        share_limit_action: String,
        dlspeed: i64,
        eta: i64,
        num_seeds: i64,
        num_leechs: i64,
    }

    #[derive(Clone)]
    struct MockFile {
        index: usize,
        name: String,
        size: u64,
        priority: u8,
        progress: f64,
    }

    struct MockQbtState {
        torrent_name: String,
        infohash: String,
        files: Vec<MockFile>,
        job: Option<MockJob>,
        stage_file_on_start: Option<(PathBuf, Vec<u8>)>,
        progress_steps: VecDeque<f64>,
        stop_calls: usize,
        delete_calls: usize,
        deleted_with_files: bool,
        corrupt_priority_on_add: bool,
        bad_share_limit_action: bool,
    }

    impl MockQbtState {
        fn new(torrent_name: &str, files: Vec<MockFile>) -> Self {
            Self {
                torrent_name: torrent_name.to_string(),
                infohash: TEST_INFOHASH.to_string(),
                files,
                job: None,
                stage_file_on_start: None,
                progress_steps: VecDeque::from(vec![0.5, 1.0]),
                stop_calls: 0,
                delete_calls: 0,
                deleted_with_files: false,
                corrupt_priority_on_add: false,
                bad_share_limit_action: false,
            }
        }
    }

    fn parse_form(body: &str) -> HashMap<String, String> {
        url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect()
    }

    async fn spawn_mock_qbt(
        state: Arc<StdMutex<MockQbtState>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let (target, content_len) = {
                        let header_text = String::from_utf8_lossy(&buf[..header_end]);
                        let mut lines = header_text.lines();
                        let req_line = lines.next().unwrap_or("");
                        let mut parts = req_line.split_whitespace();
                        let _method = parts.next().unwrap_or("GET");
                        let target = parts.next().unwrap_or("/").to_string();
                        let mut content_len = 0usize;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        (target, content_len)
                    };
                    while buf.len() < header_end + content_len {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len])
                        .into_owned();
                    let (path, _query) = target.split_once('?').unwrap_or((target.as_str(), ""));

                    let (status, resp_body) = {
                        let mut st = state.lock().unwrap();
                        match path {
                            "/api/v2/app/version" => (200, "v5.2.3".to_string()),
                            "/api/v2/app/webapiVersion" => (200, "2.14.1".to_string()),
                            "/api/v2/torrents/fetchMetadata" => {
                                let files_json: Vec<serde_json::Value> = st
                                    .files
                                    .iter()
                                    .map(|f| {
                                        serde_json::json!({
                                            "index": f.index,
                                            "path": f.name,
                                            "length": f.size,
                                        })
                                    })
                                    .collect();
                                let payload = serde_json::json!({
                                    "hash": st.infohash,
                                    "infohash_v1": st.infohash,
                                    "info": {
                                        "name": st.torrent_name,
                                        "files": files_json,
                                    },
                                });
                                (200, payload.to_string())
                            }
                            "/api/v2/torrents/add" => {
                                let form = parse_form(&body);
                                let save_path = form.get("savepath").cloned().unwrap_or_default();
                                let tags = form.get("tags").cloned().unwrap_or_default();
                                let prios: Vec<u8> = form
                                    .get("filePriorities")
                                    .map(|s| {
                                        s.split(',').filter_map(|p| p.parse::<u8>().ok()).collect()
                                    })
                                    .unwrap_or_default();
                                let corrupt_priority = st.corrupt_priority_on_add;
                                for (i, p) in prios.iter().enumerate() {
                                    if let Some(f) = st.files.get_mut(i) {
                                        f.priority = if corrupt_priority { 1 } else { *p };
                                    }
                                }
                                let content_path = PathBuf::from(&save_path)
                                    .join(&st.torrent_name)
                                    .to_string_lossy()
                                    .into_owned();
                                let hash = st.infohash.clone();
                                st.job = Some(MockJob {
                                    hash: hash.clone(),
                                    save_path,
                                    content_path,
                                    tags,
                                    state: "stoppedDL".into(),
                                    ratio_limit: -2.0,
                                    seeding_time_limit: -2,
                                    inactive_seeding_time_limit: -2,
                                    share_limit_action: "Default".into(),
                                    dlspeed: 0,
                                    eta: 8_640_000,
                                    num_seeds: 3,
                                    num_leechs: 1,
                                });
                                let resp = serde_json::json!({
                                    "added_torrent_ids": [hash],
                                    "success_count": 1,
                                    "pending_count": 0,
                                    "failure_count": 0,
                                });
                                (200, resp.to_string())
                            }
                            "/api/v2/torrents/info" => {
                                let arr = match &st.job {
                                    Some(j) => serde_json::json!([{
                                        "hash": j.hash,
                                        "save_path": j.save_path,
                                        "content_path": j.content_path,
                                        "tags": j.tags,
                                        "state": j.state,
                                        "ratio_limit": j.ratio_limit,
                                        "seeding_time_limit": j.seeding_time_limit,
                                        "inactive_seeding_time_limit": j.inactive_seeding_time_limit,
                                        "share_limit_action": j.share_limit_action,
                                        "dlspeed": j.dlspeed,
                                        "eta": j.eta,
                                        "num_seeds": j.num_seeds,
                                        "num_leechs": j.num_leechs,
                                    }]),
                                    None => serde_json::json!([]),
                                };
                                (200, arr.to_string())
                            }
                            "/api/v2/torrents/files" => {
                                let is_downloading =
                                    st.job.as_ref().is_some_and(|j| j.state == "downloading");
                                if is_downloading && let Some(step) = st.progress_steps.pop_front()
                                {
                                    for f in &mut st.files {
                                        if f.priority > 0 {
                                            f.progress = step;
                                        }
                                    }
                                }
                                let arr: Vec<serde_json::Value> = st
                                    .files
                                    .iter()
                                    .map(|f| {
                                        serde_json::json!({
                                            "index": f.index,
                                            "name": f.name,
                                            "size": f.size,
                                            "priority": f.priority,
                                            "progress": f.progress,
                                        })
                                    })
                                    .collect();
                                (200, serde_json::Value::Array(arr).to_string())
                            }
                            "/api/v2/torrents/filePrio" => {
                                let form = parse_form(&body);
                                let prio: u8 = form
                                    .get("priority")
                                    .and_then(|s| s.parse().ok())
                                    .unwrap_or(0);
                                let idxs: Vec<usize> = form
                                    .get("id")
                                    .map(|s| s.split('|').filter_map(|p| p.parse().ok()).collect())
                                    .unwrap_or_default();
                                for idx in idxs {
                                    if let Some(f) = st.files.iter_mut().find(|f| f.index == idx) {
                                        f.priority = prio;
                                    }
                                }
                                (200, String::new())
                            }
                            "/api/v2/torrents/setShareLimits" => {
                                let bad_action = st.bad_share_limit_action;
                                if let Some(j) = st.job.as_mut() {
                                    j.ratio_limit = 0.0;
                                    j.seeding_time_limit = 0;
                                    j.inactive_seeding_time_limit = 0;
                                    j.share_limit_action = if bad_action {
                                        "Remove".into()
                                    } else {
                                        "Stop".into()
                                    };
                                }
                                (200, String::new())
                            }
                            "/api/v2/torrents/start" => {
                                if let Some(j) = st.job.as_mut() {
                                    j.state = "downloading".into();
                                    j.dlspeed = 1024;
                                    j.eta = 5;
                                }
                                if let Some((path, data)) = st.stage_file_on_start.clone() {
                                    if let Some(parent) = path.parent() {
                                        let _ = fs::create_dir_all(parent);
                                    }
                                    let _ = fs::write(path, data);
                                }
                                (200, String::new())
                            }
                            "/api/v2/torrents/stop" => {
                                st.stop_calls += 1;
                                if let Some(j) = st.job.as_mut() {
                                    j.state = "stoppedDL".into();
                                    j.dlspeed = 0;
                                }
                                (200, String::new())
                            }
                            "/api/v2/torrents/delete" => {
                                st.delete_calls += 1;
                                let form = parse_form(&body);
                                if form.get("deleteFiles").map(String::as_str) != Some("false") {
                                    st.deleted_with_files = true;
                                }
                                st.job = None;
                                (200, String::new())
                            }
                            _ => (404, "not found".to_string()),
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        (base_url, handle)
    }

    fn test_config(roms_root: &Path) -> Config {
        Config {
            roms_root: roms_root.to_path_buf(),
            bios_root: roms_root.join("BIOS"),
            cache_dir: roms_root.join(".cache"),
            log_file: roms_root.join("retrofetch.log"),
            default_limit: 50,
            dry_run: false,
            region_priority: vec!["USA".into()],
            exclude_keywords: vec![],
            max_game_size_gb: None,
            max_concurrent_downloads: 2,
            extract_archives: false,
            torrent_mode: TorrentMode::Managed,
            qbittorrent_path: None,
            qbittorrent_url: "http://127.0.0.1:8080".into(),
            source_fallback_by_class: Default::default(),
            ranking_sources_by_class: Default::default(),
        }
    }

    fn sample_candidate(
        filename: &str,
        internal_path: &str,
        index: usize,
        size: u64,
    ) -> DownloadCandidate {
        let mut c = DownloadCandidate::new(
            "https://minerva.example/col.torrent",
            filename,
            "minerva_torrent",
        );
        c.expected_size = Some(size);
        c.extra.insert(
            "torrent_url".into(),
            serde_json::Value::String("https://minerva.example/col.torrent".into()),
        );
        c.extra.insert(
            "torrent_infohash".into(),
            serde_json::Value::String(TEST_INFOHASH.into()),
        );
        c.extra.insert(
            "torrent_internal_path".into(),
            serde_json::Value::String(internal_path.into()),
        );
        c.extra.insert(
            "torrent_file_index".into(),
            serde_json::Value::Number(serde_json::Number::from(index)),
        );
        c.extra.insert(
            "torrent_name".into(),
            serde_json::Value::String("Nintendo - NES".into()),
        );
        c
    }

    #[test]
    fn qbittorrent_file_path_prefixes_collection_name() {
        assert_eq!(
            TorrentCoordinator::qbittorrent_file_path("Collection", "Game (USA).zip"),
            "Collection/Game (USA).zip"
        );
        assert_eq!(
            TorrentCoordinator::qbittorrent_file_path("Collection", "Collection/Game (USA).zip"),
            "Collection/Game (USA).zip"
        );
    }

    #[test]
    fn runtime_record_round_trips_and_rejects_invalid_records() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(RUNTIME_RECORD);
        let exe = dir.path().join("qbittorrent");
        let rec = ManagedRuntimeRecord {
            api_key: TEST_API_KEY.into(),
            port: 12345,
            executable: exe.clone(),
            pid: Some(4242),
            launch_time: Some(1_700_000_000),
        };
        write_runtime_record(&path, &rec).unwrap();
        assert_eq!(read_runtime_record(&path), Some(rec));

        // Mismatched pid/launch_time must be rejected
        fs::write(
            &path,
            format!(
                r#"{{"api_key":"{TEST_API_KEY}","port":12345,"executable":"{}","pid":42,"launch_time":null}}"#,
                exe.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        assert_eq!(read_runtime_record(&path), None);
    }

    #[test]
    fn validate_winget_show_enforces_pinned_release() {
        let good = format!(
            "Found qBittorrent [{QBITTORRENT_PACKAGE_ID}]\n\
             Version: {QBITTORRENT_VERSION}\n\
             Publisher: {QBITTORRENT_PUBLISHER}\n\
             Installer Url: {}\n\
             Installer SHA256: {QBITTORRENT_INSTALLER_SHA256}\n",
            QBITTORRENT_INSTALLER_URL
                .rsplit_once("/download")
                .unwrap()
                .0
        );
        assert!(validate_winget_show(&good).is_ok());
        assert!(validate_winget_show("Version: 9.9.9").is_err());
    }

    #[tokio::test]
    async fn transfer_and_finalize_single_selected_file_only() {
        let dir = TempDir::new().unwrap();
        let roms_root = dir.path().join("ROMs");
        let target_dir = roms_root.join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let payload = b"NES-ROM-DATA-BYTES".to_vec();
        let stage_file = target_dir
            .join(".retrofetch-staging")
            .join(TEST_INFOHASH)
            .join("Nintendo - NES")
            .join("Mario (USA).zip");

        let mut mock = MockQbtState::new(
            "Nintendo - NES",
            vec![
                MockFile {
                    index: 0,
                    name: "Nintendo - NES/Other (USA).zip".into(),
                    size: 99,
                    priority: 0,
                    progress: 0.0,
                },
                MockFile {
                    index: 1,
                    name: "Nintendo - NES/Mario (USA).zip".into(),
                    size: payload.len() as u64,
                    priority: 0,
                    progress: 0.0,
                },
            ],
        );
        mock.stage_file_on_start = Some((stage_file, payload.clone()));
        let mock = Arc::new(StdMutex::new(mock));
        let (base_url, server) = spawn_mock_qbt(Arc::clone(&mock)).await;

        let client = QbittorrentClient::new(&base_url, TEST_API_KEY).unwrap();
        let coordinator = Arc::new(
            TorrentCoordinator::new(test_config(&roms_root), None)
                .with_client(client)
                .with_poll_interval(Duration::from_millis(10)),
        );
        let state = Arc::new(StdMutex::new(State::new("nes")));
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        let candidate = sample_candidate(
            "Mario (USA).zip",
            "Mario (USA).zip",
            1,
            payload.len() as u64,
        );
        let source = TorrentTransferSource::new(
            Arc::clone(&coordinator),
            "minerva_torrent",
            "Mario (USA)",
            "item-1",
            Arc::clone(&state),
        )
        .with_event_bus(bus);

        let final_path = source
            .download(&candidate, &target_dir, None)
            .await
            .unwrap();
        assert_eq!(fs::read(&final_path).unwrap(), payload);
        assert!(
            fs::canonicalize(&final_path)
                .unwrap()
                .starts_with(fs::canonicalize(&target_dir).unwrap())
        );

        // Verify qBittorrent detached with deleteFiles=false and never touched file 0
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.delete_calls, 1);
            assert!(!st.deleted_with_files);
            assert_eq!(st.files[0].priority, 0);
            assert_eq!(st.files[1].priority, 1);
        }

        // Verify persisted state recorded finalizing phase and completed bytes
        {
            let st = state.lock().unwrap();
            let entry = st
                .games
                .iter()
                .find(|g| g.item_id.as_deref() == Some("item-1"))
                .unwrap();
            assert_eq!(entry.phase, Some(TransferPhase::Finalizing));
            assert_eq!(entry.completed_bytes, payload.len() as u64);
            assert_eq!(entry.selected_file_ids, vec![1]);
        }

        // Verify events were emitted
        let mut saw_bytes = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, DownloadEvent::GameBytes { .. }) {
                saw_bytes = true;
            }
        }
        assert!(saw_bytes);

        coordinator.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn rejects_broadened_file_priority_vector() {
        let dir = TempDir::new().unwrap();
        let roms_root = dir.path().join("ROMs");
        let target_dir = roms_root.join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let mut mock = MockQbtState::new(
            "Nintendo - NES",
            vec![
                MockFile {
                    index: 0,
                    name: "Nintendo - NES/Other (USA).zip".into(),
                    size: 99,
                    priority: 0,
                    progress: 0.0,
                },
                MockFile {
                    index: 1,
                    name: "Nintendo - NES/Mario (USA).zip".into(),
                    size: 16,
                    priority: 0,
                    progress: 0.0,
                },
            ],
        );
        mock.corrupt_priority_on_add = true;
        let mock = Arc::new(StdMutex::new(mock));
        let (base_url, server) = spawn_mock_qbt(Arc::clone(&mock)).await;

        let client = QbittorrentClient::new(&base_url, TEST_API_KEY).unwrap();
        let coordinator = TorrentCoordinator::new(test_config(&roms_root), None)
            .with_client(client)
            .with_poll_interval(Duration::from_millis(10));
        let state = Arc::new(StdMutex::new(State::new("nes")));
        let candidate = sample_candidate("Mario (USA).zip", "Mario (USA).zip", 1, 16);

        let err = coordinator
            .transfer(
                &candidate,
                &target_dir,
                "Mario (USA)",
                "item-1",
                &state,
                None,
            )
            .await
            .unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.contains("exact file priority vector"));

        coordinator.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn rejects_unowned_existing_job_without_stopping_or_deleting_it() {
        let dir = TempDir::new().unwrap();
        let roms_root = dir.path().join("ROMs");
        let target_dir = roms_root.join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let mut mock = MockQbtState::new(
            "Nintendo - NES",
            vec![MockFile {
                index: 0,
                name: "Nintendo - NES/Mario (USA).zip".into(),
                size: 16,
                priority: 1,
                progress: 0.5,
            }],
        );
        mock.job = Some(MockJob {
            hash: TEST_INFOHASH.into(),
            save_path: "/unrelated/user/downloads".into(),
            content_path: "/unrelated/user/downloads/Nintendo - NES".into(),
            tags: "user-personal-tag".into(),
            state: "downloading".into(),
            ratio_limit: -2.0,
            seeding_time_limit: -2,
            inactive_seeding_time_limit: -2,
            share_limit_action: "Default".into(),
            dlspeed: 500,
            eta: 10,
            num_seeds: 2,
            num_leechs: 0,
        });
        let mock = Arc::new(StdMutex::new(mock));
        let (base_url, server) = spawn_mock_qbt(Arc::clone(&mock)).await;

        let client = QbittorrentClient::new(&base_url, TEST_API_KEY).unwrap();
        let coordinator = TorrentCoordinator::new(test_config(&roms_root), None)
            .with_client(client)
            .with_poll_interval(Duration::from_millis(10));
        let state = Arc::new(StdMutex::new(State::new("nes")));
        let candidate = sample_candidate("Mario (USA).zip", "Mario (USA).zip", 0, 16);

        let err = coordinator
            .transfer(
                &candidate,
                &target_dir,
                "Mario (USA)",
                "item-1",
                &state,
                None,
            )
            .await
            .unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.contains("not owned by Retrofetch"));

        {
            let st = mock.lock().unwrap();
            assert_eq!(st.stop_calls, 0);
            assert_eq!(st.delete_calls, 0);
            assert!(st.job.is_some());
        }

        coordinator.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn rejects_insufficient_free_disk_space() {
        let dir = TempDir::new().unwrap();
        let roms_root = dir.path().join("ROMs");
        let target_dir = roms_root.join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let mock = Arc::new(StdMutex::new(MockQbtState::new(
            "Nintendo - NES",
            vec![MockFile {
                index: 0,
                name: "Nintendo - NES/Mario (USA).zip".into(),
                size: 1024,
                priority: 0,
                progress: 0.0,
            }],
        )));
        let (base_url, server) = spawn_mock_qbt(Arc::clone(&mock)).await;

        let client = QbittorrentClient::new(&base_url, TEST_API_KEY).unwrap();
        let coordinator = TorrentCoordinator::new(test_config(&roms_root), None)
            .with_client(client)
            .with_free_space_override(1024); // below 64 MiB safety margin
        let state = Arc::new(StdMutex::new(State::new("nes")));
        let candidate = sample_candidate("Mario (USA).zip", "Mario (USA).zip", 0, 1024);

        let err = coordinator
            .transfer(
                &candidate,
                &target_dir,
                "Mario (USA)",
                "item-1",
                &state,
                None,
            )
            .await
            .unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.contains("insufficient free space"));

        coordinator.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_stops_job_and_persists_cancelled_state() {
        let dir = TempDir::new().unwrap();
        let roms_root = dir.path().join("ROMs");
        let target_dir = roms_root.join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let mut mock = MockQbtState::new(
            "Nintendo - NES",
            vec![MockFile {
                index: 0,
                name: "Nintendo - NES/Mario (USA).zip".into(),
                size: 1000,
                priority: 0,
                progress: 0.0,
            }],
        );
        mock.progress_steps = VecDeque::from(vec![0.1, 0.2, 0.3, 0.4]);
        let mock = Arc::new(StdMutex::new(mock));
        let (base_url, server) = spawn_mock_qbt(Arc::clone(&mock)).await;

        let stop = CancellationToken::new();
        let stop_clone = stop.clone();
        let client = QbittorrentClient::new(&base_url, TEST_API_KEY).unwrap();
        let coordinator = TorrentCoordinator::new(test_config(&roms_root), Some(stop))
            .with_client(client)
            .with_poll_interval(Duration::from_millis(20));
        let state = Arc::new(StdMutex::new(State::new("nes")));
        let candidate = sample_candidate("Mario (USA).zip", "Mario (USA).zip", 0, 1000);

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            stop_clone.cancel();
        });

        let err = coordinator
            .transfer(
                &candidate,
                &target_dir,
                "Mario (USA)",
                "item-1",
                &state,
                None,
            )
            .await
            .unwrap_err();
        assert!(err.cancelled);

        {
            let st = state.lock().unwrap();
            let entry = st
                .games
                .iter()
                .find(|g| g.item_id.as_deref() == Some("item-1"))
                .unwrap();
            assert_eq!(entry.status, GameStatus::Cancelled);
            assert_eq!(entry.outcome, Some(TerminalOutcome::Cancelled));
        }

        coordinator.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn transfer_source_recovers_already_finalized_file() {
        let dir = TempDir::new().unwrap();
        let roms_root = dir.path().join("ROMs");
        let target_dir = roms_root.join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let payload = b"ALREADY-FINALIZED";
        let final_file = target_dir.join("Mario (USA).zip");
        fs::write(&final_file, payload).unwrap();

        let mut st = State::new("nes");
        let mut entry = GameEntry::new("Mario (USA)");
        entry.item_id = Some("item-1".into());
        entry.phase = Some(TransferPhase::Finalizing);
        entry.infohash = Some(TEST_INFOHASH.into());
        entry.selected_paths = vec!["Mario (USA).zip".into()];
        entry.final_path = Some(final_file.to_string_lossy().into_owned());
        st.games.push(entry);

        let state = Arc::new(StdMutex::new(st));
        let coordinator = Arc::new(TorrentCoordinator::new(test_config(&roms_root), None));
        let source = TorrentTransferSource::new(
            Arc::clone(&coordinator),
            "minerva_torrent",
            "Mario (USA)",
            "item-1",
            Arc::clone(&state),
        );
        let candidate = sample_candidate(
            "Mario (USA).zip",
            "Mario (USA).zip",
            0,
            payload.len() as u64,
        );

        // No qBittorrent client is configured — recovery must succeed purely from disk+state.
        let recovered = source
            .download(&candidate, &target_dir, None)
            .await
            .unwrap();
        assert_eq!(
            fs::canonicalize(&recovered).unwrap(),
            fs::canonicalize(&final_file).unwrap()
        );
    }
}
