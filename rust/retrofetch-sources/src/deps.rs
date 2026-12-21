//! Cross-platform runtime dependency discovery, capability reporting, and
//! automatic one-click installation for Retrofetch's optional full-feature tools.
//!
//! Covers:
//! - **qBittorrent 5.2.3** (managed BitTorrent / Minerva torrent provider)
//! - **RAR Extractor** (`unrar` / `unar` / `bsdtar` / `7z` for `.rar` archive extraction)
//! - **Android Platform-Tools (`adb`)** (Android handheld inspection & safe additive transfers)
//!
//! Built-in pure-Rust capabilities (ZIP/7z/TAR extraction, streaming XML DAT verification,
//! and optional compile-time Chrome TLS impersonation) are reported alongside runtime tools.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", windows))]
use std::process::Command;

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use retrofetch_core::config::user_config_dir;

use crate::qbittorrent::{QBITTORRENT_VERSION, discover_qbittorrent};
use crate::torrent::{
    InstallProgressCallback, auto_install_qbittorrent, download_verified_artifact,
};
use crate::types::{SourceError, SourceResult};

const PLATFORM_TOOLS_MAX_ZIP_BYTES: usize = 128 * 1024 * 1024;
const PLATFORM_TOOLS_MAX_EXTRACT_BYTES: u64 = 512 * 1024 * 1024;

pub const ANDROID_PLATFORM_TOOLS_MACOS_URL: &str =
    "https://dl.google.com/android/repository/platform-tools-latest-darwin.zip";
pub const ANDROID_PLATFORM_TOOLS_LINUX_URL: &str =
    "https://dl.google.com/android/repository/platform-tools-latest-linux.zip";
pub const ANDROID_PLATFORM_TOOLS_WINDOWS_URL: &str =
    "https://dl.google.com/android/repository/platform-tools-latest-windows.zip";

/// External runtime dependency managed or inspected by Retrofetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyId {
    Qbittorrent,
    RarExtractor,
    Adb,
}

impl DependencyId {
    /// All runtime dependencies in display/setup order.
    pub const ALL: &'static [DependencyId] = &[
        DependencyId::Qbittorrent,
        DependencyId::RarExtractor,
        DependencyId::Adb,
    ];

    /// Stable CLI/JSON identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qbittorrent",
            Self::RarExtractor => "rar",
            Self::Adb => "adb",
        }
    }

    /// Parse a user-supplied dependency selector (`qbittorrent`, `rar`, `adb`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "qbittorrent" | "qbt" | "torrent" => Some(Self::Qbittorrent),
            "rar" | "unar" | "unrar" | "7z" | "rar_extractor" => Some(Self::RarExtractor),
            "adb" | "handheld" | "platform-tools" => Some(Self::Adb),
            _ => None,
        }
    }

    /// Human-readable display label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qBittorrent 5.2.3",
            Self::RarExtractor => "RAR Extractor (unar/unrar/bsdtar/7z)",
            Self::Adb => "Android Platform-Tools (adb)",
        }
    }

    /// Feature unlocked by this dependency.
    #[must_use]
    pub const fn feature_summary(self) -> &'static str {
        match self {
            Self::Qbittorrent => "Managed BitTorrent & Minerva torrent downloads",
            Self::RarExtractor => "Opt-in extraction of .rar ROM archives",
            Self::Adb => "Android handheld inspect & safe ROM transfers",
        }
    }
}

/// Live inspection record for one external runtime dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyStatus {
    pub id: DependencyId,
    pub name: String,
    pub feature: String,
    pub installed: bool,
    pub path: Option<PathBuf>,
    pub auto_installable: bool,
    pub detail: String,
}

/// Status of a built-in (zero-external-dep) Retrofetch engine capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityStatus {
    pub name: String,
    pub available: bool,
    pub detail: String,
}

/// Full dependency and capability snapshot for CLI `setup --check` and TUI Dependencies modal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyReport {
    pub platform: String,
    pub dependencies: Vec<DependencyStatus>,
    pub capabilities: Vec<CapabilityStatus>,
}

impl DependencyReport {
    /// True when every runtime dependency is installed and ready.
    #[must_use]
    pub fn all_ready(&self) -> bool {
        self.dependencies.iter().all(|d| d.installed)
    }

    /// Count of missing runtime dependencies.
    #[must_use]
    pub fn missing_count(&self) -> usize {
        self.dependencies.iter().filter(|d| !d.installed).count()
    }
}

/// Directory holding Retrofetch-managed auxiliary tools (`platform-tools`, etc.).
#[must_use]
pub fn managed_tools_dir() -> PathBuf {
    user_config_dir().join("tools")
}

/// Locate an executable by name on the process `PATH`.
#[must_use]
pub fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let candidates: Vec<String> = if cfg!(windows) && !binary.to_ascii_lowercase().ends_with(".exe")
    {
        vec![format!("{binary}.exe"), binary.to_string()]
    } else {
        vec![binary.to_string()]
    };
    for dir in std::env::split_paths(&path_var) {
        for cand in &candidates {
            let full = dir.join(cand);
            if is_runnable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

fn is_runnable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve `adb` from `$PATH` or Retrofetch's managed `tools/platform-tools` directory.
#[must_use]
pub fn resolve_adb_binary() -> Option<PathBuf> {
    resolve_adb_binary_with(&managed_tools_dir(), true)
}

pub(crate) fn resolve_adb_binary_with(tools_dir: &Path, check_path: bool) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) { "adb.exe" } else { "adb" };
    let managed = tools_dir.join("platform-tools").join(bin_name);
    if is_runnable_file(&managed) {
        return Some(managed);
    }
    if check_path {
        return find_on_path("adb");
    }
    None
}

/// Detect any supported external RAR extractor (`unrar`, `unar`, `bsdtar`, `7z`).
#[must_use]
pub fn detect_rar_extractor() -> Option<(String, PathBuf)> {
    for tool in ["unrar", "unar", "bsdtar", "7z"] {
        if let Some(path) = find_on_path(tool) {
            return Some((tool.to_string(), path));
        }
    }
    None
}

/// Inspect all runtime dependencies and built-in capabilities without mutating disk or network.
#[must_use]
pub fn inspect_dependencies(explicit_qb: Option<&Path>) -> DependencyReport {
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);

    let qb_path = discover_qbittorrent(explicit_qb).ok().flatten();
    let qb_auto = cfg!(any(target_os = "macos", windows))
        || (cfg!(target_os = "linux") && cfg!(target_arch = "x86_64"));
    let qb_status = DependencyStatus {
        id: DependencyId::Qbittorrent,
        name: DependencyId::Qbittorrent.display_name().to_string(),
        feature: DependencyId::Qbittorrent.feature_summary().to_string(),
        installed: qb_path.is_some(),
        detail: match &qb_path {
            Some(p) => format!("Ready ({})", p.display()),
            None if cfg!(target_os = "macos") => {
                format!(
                    "Missing — auto-installs official {QBITTORRENT_VERSION} DMG (SHA-256 verified)"
                )
            }
            None if cfg!(windows) => {
                format!(
                    "Missing — auto-installs official {QBITTORRENT_VERSION} via WinGet / verified installer"
                )
            }
            None if cfg!(all(target_os = "linux", target_arch = "x86_64")) => {
                format!(
                    "Missing — auto-installs official {QBITTORRENT_VERSION} AppImage (SHA-256 verified)"
                )
            }
            None => "Missing — install qbittorrent-nox via your distro package manager".to_string(),
        },
        path: qb_path,
        auto_installable: qb_auto,
    };

    let rar = detect_rar_extractor();
    let rar_auto = (cfg!(target_os = "macos") && find_on_path("brew").is_some())
        || (cfg!(windows) && find_on_path("winget").is_some());
    let rar_status = DependencyStatus {
        id: DependencyId::RarExtractor,
        name: DependencyId::RarExtractor.display_name().to_string(),
        feature: DependencyId::RarExtractor.feature_summary().to_string(),
        installed: rar.is_some(),
        detail: match &rar {
            Some((tool, p)) => format!("Ready ({tool} at {})", p.display()),
            None if cfg!(target_os = "macos") => {
                "Missing — auto-installs `unar` via Homebrew".to_string()
            }
            None if cfg!(windows) => "Missing — auto-installs `7-Zip` via WinGet".to_string(),
            None => "Missing — install `unar`, `unrar`, `bsdtar`, or `p7zip-full`".to_string(),
        },
        path: rar.map(|(_, p)| p),
        auto_installable: rar_auto,
    };

    let adb_path = resolve_adb_binary();
    let adb_auto = cfg!(any(target_os = "macos", target_os = "linux", windows));
    let adb_status = DependencyStatus {
        id: DependencyId::Adb,
        name: DependencyId::Adb.display_name().to_string(),
        feature: DependencyId::Adb.feature_summary().to_string(),
        installed: adb_path.is_some(),
        detail: match &adb_path {
            Some(p) => format!("Ready ({})", p.display()),
            None => "Missing — auto-installs official Google Android Platform-Tools".to_string(),
        },
        path: adb_path,
        auto_installable: adb_auto,
    };

    let impersonate_enabled = cfg!(feature = "impersonate");
    let capabilities = vec![
        CapabilityStatus {
            name: "ZIP / 7z / TAR Extraction".to_string(),
            available: true,
            detail: "Built-in pure Rust (zip, sevenz-rust2, tar)".to_string(),
        },
        CapabilityStatus {
            name: "Streaming XML DAT Verifier".to_string(),
            available: true,
            detail: "Built-in pure Rust (quick-xml + Rayon multi-core hashing)".to_string(),
        },
        CapabilityStatus {
            name: "Chrome TLS Impersonation".to_string(),
            available: impersonate_enabled,
            detail: if impersonate_enabled {
                "Enabled (wreq Chrome149 TLS/H2 fingerprint)".to_string()
            } else {
                "Standard rustls HTTP/2 (rebuild with `--features impersonate` for Cloudflare archives)"
                    .to_string()
            },
        },
    ];

    DependencyReport {
        platform,
        dependencies: vec![qb_status, rar_status, adb_status],
        capabilities,
    }
}

/// Safely extract a Platform-Tools ZIP into `dest_dir` with zip-slip, symlink, and size-cap checks.
pub(crate) fn extract_platform_tools_zip(
    zip_path: &Path,
    dest_dir: &Path,
) -> SourceResult<PathBuf> {
    let file = File::open(zip_path).map_err(|err| {
        SourceError::unavailable(format!("failed to open platform-tools archive: {err}"))
    })?;
    let mut archive = ZipArchive::new(file).map_err(|err| {
        SourceError::permanent(format!("invalid platform-tools ZIP archive: {err}"))
    })?;

    let staging = dest_dir.join(".platform-tools-staging");
    let target = dest_dir.join("platform-tools");
    let backup = dest_dir.join(".platform-tools-prev");
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&backup);
    fs::create_dir_all(&staging)
        .map_err(|err| SourceError::unavailable(format!("failed to create staging dir: {err}")))?;

    let mut total_written: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];

    let extract_res: SourceResult<()> = (|| {
        for idx in 0..archive.len() {
            let mut entry = archive.by_index(idx).map_err(|err| {
                SourceError::permanent(format!("corrupt ZIP entry in platform-tools: {err}"))
            })?;
            if entry.is_symlink() {
                continue;
            }
            let Some(enclosed) = entry.enclosed_name() else {
                return Err(SourceError::permanent(
                    "unsafe path traversal in platform-tools archive",
                ));
            };
            // Official Google ZIP prefixes every member with `platform-tools/`.
            let rel = enclosed.strip_prefix("platform-tools").unwrap_or(&enclosed);
            if rel.as_os_str().is_empty() {
                continue;
            }
            let out_path = staging.join(rel);
            if entry.is_dir() {
                fs::create_dir_all(&out_path).map_err(|err| {
                    SourceError::unavailable(format!("failed to create directory: {err}"))
                })?;
                continue;
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    SourceError::unavailable(format!("failed to create parent directory: {err}"))
                })?;
            }
            let mut dst = File::create(&out_path).map_err(|err| {
                SourceError::unavailable(format!("failed to write extracted tool file: {err}"))
            })?;
            loop {
                let n = entry.read(&mut buf).map_err(|err| {
                    SourceError::unavailable(format!("failed reading platform-tools entry: {err}"))
                })?;
                if n == 0 {
                    break;
                }
                total_written = total_written.saturating_add(n as u64);
                if total_written > PLATFORM_TOOLS_MAX_EXTRACT_BYTES {
                    return Err(SourceError::permanent(
                        "platform-tools archive exceeded maximum extracted size",
                    ));
                }
                dst.write_all(&buf[..n]).map_err(|err| {
                    SourceError::unavailable(format!("failed writing platform-tools file: {err}"))
                })?;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some(mode) = entry.unix_mode() {
                    let clean_mode = (mode & 0o777) | 0o600;
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(clean_mode));
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let bin_name = if cfg!(windows) { "adb.exe" } else { "adb" };
    let staged_adb = staging.join(bin_name);
    if !staged_adb.is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err(SourceError::permanent(
            "downloaded platform-tools archive did not contain adb",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staged_adb, fs::Permissions::from_mode(0o755));
    }

    if target.exists() {
        let _ = fs::rename(&target, &backup);
    }
    if let Err(err) = fs::rename(&staging, &target) {
        if backup.exists() {
            let _ = fs::rename(&backup, &target);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(SourceError::unavailable(format!(
            "failed to install platform-tools into managed dir: {err}"
        )));
    }
    let _ = fs::remove_dir_all(&backup);

    Ok(target.join(bin_name))
}

/// Download and install official Google Android Platform-Tools (`adb`) into Retrofetch's
/// managed tools directory.
pub async fn install_adb(progress: Option<InstallProgressCallback>) -> SourceResult<PathBuf> {
    if let Some(existing) = resolve_adb_binary() {
        if let Some(cb) = &progress {
            cb("Android Platform-Tools (adb) already installed", 1, Some(1));
        }
        return Ok(existing);
    }

    let url = if cfg!(target_os = "macos") {
        ANDROID_PLATFORM_TOOLS_MACOS_URL
    } else if cfg!(target_os = "linux") {
        ANDROID_PLATFORM_TOOLS_LINUX_URL
    } else if cfg!(windows) {
        ANDROID_PLATFORM_TOOLS_WINDOWS_URL
    } else {
        return Err(SourceError::unavailable(
            "Automatic ADB install is not supported on this platform",
        ));
    };

    let tools_dir = managed_tools_dir();
    let zip_dest = tools_dir.join("platform-tools-latest.zip");
    download_verified_artifact(
        url,
        None,
        &zip_dest,
        PLATFORM_TOOLS_MAX_ZIP_BYTES,
        "Android Platform-Tools (adb)",
        progress.as_ref(),
    )
    .await?;

    let progress_cb = progress.clone();
    let zip_for_extract = zip_dest.clone();
    let tools_for_extract = tools_dir.clone();
    let adb_path = tokio::task::spawn_blocking(move || -> SourceResult<PathBuf> {
        if let Some(cb) = &progress_cb {
            cb("Extracting Android Platform-Tools…", 0, None);
        }
        let installed = extract_platform_tools_zip(&zip_for_extract, &tools_for_extract)?;
        let _ = fs::remove_file(&zip_for_extract);
        Ok(installed)
    })
    .await
    .map_err(|err| SourceError::unavailable(format!("ADB extraction worker failed: {err}")))??;

    if let Some(cb) = &progress {
        cb("Android Platform-Tools (adb) ready", 1, Some(1));
    }
    Ok(adb_path)
}

/// Install a supported external RAR extractor if none is currently present.
pub async fn install_rar_extractor(
    progress: Option<InstallProgressCallback>,
) -> SourceResult<PathBuf> {
    if let Some((_, existing)) = detect_rar_extractor() {
        if let Some(cb) = &progress {
            cb("RAR extractor already available", 1, Some(1));
        }
        return Ok(existing);
    }

    #[cfg(target_os = "macos")]
    {
        let Some(brew) = find_on_path("brew") else {
            return Err(SourceError::unavailable(
                "No RAR extractor found and Homebrew is unavailable; install `unar` or `p7zip`",
            ));
        };
        if let Some(cb) = &progress {
            cb("Installing `unar` via Homebrew…", 0, None);
        }
        let status = tokio::task::spawn_blocking(move || {
            Command::new(brew).args(["install", "unar"]).output()
        })
        .await
        .map_err(|err| SourceError::unavailable(format!("Homebrew worker failed: {err}")))?
        .map_err(|err| SourceError::unavailable(format!("failed to invoke brew: {err}")))?;
        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr).trim().to_string();
            return Err(SourceError::unavailable(format!(
                "brew install unar failed: {stderr}"
            )));
        }
        let (_, path) = detect_rar_extractor().ok_or_else(|| {
            SourceError::unavailable("brew install unar finished but `unar` was not found on PATH")
        })?;
        if let Some(cb) = &progress {
            cb("RAR extractor ready", 1, Some(1));
        }
        Ok(path)
    }

    #[cfg(windows)]
    {
        let Some(winget) = find_on_path("winget") else {
            return Err(SourceError::unavailable(
                "No RAR extractor found and WinGet is unavailable; install 7-Zip from https://www.7-zip.org",
            ));
        };
        if let Some(cb) = &progress {
            cb("Installing 7-Zip via WinGet…", 0, None);
        }
        let output = tokio::task::spawn_blocking(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new(winget)
                .args([
                    "install",
                    "--id",
                    "7zip.7zip",
                    "--exact",
                    "--silent",
                    "--disable-interactivity",
                    "--accept-package-agreements",
                    "--accept-source-agreements",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
        })
        .await
        .map_err(|err| SourceError::unavailable(format!("WinGet worker failed: {err}")))?
        .map_err(|err| SourceError::unavailable(format!("failed to invoke winget: {err}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(SourceError::unavailable(format!(
                "WinGet 7-Zip install failed: {stderr}"
            )));
        }
        let path = detect_rar_extractor()
            .map(|(_, p)| p)
            .or_else(|| {
                let default_7z = PathBuf::from(r"C:\Program Files\7-Zip\7z.exe");
                default_7z.is_file().then_some(default_7z)
            })
            .ok_or_else(|| {
                SourceError::unavailable("7-Zip installed; restart terminal so 7z.exe is on PATH")
            })?;
        if let Some(cb) = &progress {
            cb("RAR extractor ready", 1, Some(1));
        }
        Ok(path)
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = progress;
        Err(SourceError::unavailable(
            "Install a RAR extractor via your package manager (e.g. `sudo apt install unar` or `sudo dnf install unar`)",
        ))
    }
}

/// Auto-install one specific dependency.
pub async fn auto_install_dependency(
    id: DependencyId,
    explicit_qb: Option<&Path>,
    progress: Option<InstallProgressCallback>,
) -> SourceResult<PathBuf> {
    match id {
        DependencyId::Qbittorrent => auto_install_qbittorrent(explicit_qb, progress).await,
        DependencyId::RarExtractor => install_rar_extractor(progress).await,
        DependencyId::Adb => install_adb(progress).await,
    }
}

/// Auto-install every currently missing runtime dependency in order.
pub async fn auto_install_all_missing(
    explicit_qb: Option<&Path>,
    progress: Option<InstallProgressCallback>,
) -> Vec<(DependencyId, SourceResult<PathBuf>)> {
    let report = inspect_dependencies(explicit_qb);
    let mut results = Vec::new();
    for dep in report.dependencies {
        if dep.installed {
            continue;
        }
        let res = auto_install_dependency(dep.id, explicit_qb, progress.clone()).await;
        results.push((dep.id, res));
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn dependency_id_parsing_handles_aliases() {
        assert_eq!(
            DependencyId::parse("qbittorrent"),
            Some(DependencyId::Qbittorrent)
        );
        assert_eq!(DependencyId::parse("qbt"), Some(DependencyId::Qbittorrent));
        assert_eq!(DependencyId::parse("rar"), Some(DependencyId::RarExtractor));
        assert_eq!(DependencyId::parse("adb"), Some(DependencyId::Adb));
        assert_eq!(DependencyId::parse("unknown"), None);
    }

    #[test]
    fn extract_platform_tools_zip_installs_adb_and_rejects_traversal() {
        let tmp = TempDir::new().unwrap();

        // 1. Valid archive extracts adb cleanly into tools/platform-tools/adb
        let good_zip = tmp.path().join("good.zip");
        {
            let f = File::create(&good_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            let bin = if cfg!(windows) {
                "platform-tools/adb.exe"
            } else {
                "platform-tools/adb"
            };
            zw.start_file(bin, opts).unwrap();
            zw.write_all(b"#!/bin/sh\necho adb\n").unwrap();
            zw.finish().unwrap();
        }
        let tools_dir = tmp.path().join("tools");
        let adb_path = extract_platform_tools_zip(&good_zip, &tools_dir).unwrap();
        assert!(adb_path.is_file());
        assert_eq!(
            resolve_adb_binary_with(&tools_dir, false),
            Some(adb_path.clone())
        );

        // 2. Archive containing path traversal is rejected cleanly
        let evil_zip = tmp.path().join("evil.zip");
        {
            let f = File::create(&evil_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../../escape.txt", opts).unwrap();
            zw.write_all(b"nope").unwrap();
            zw.finish().unwrap();
        }
        let err = extract_platform_tools_zip(&evil_zip, &tools_dir).unwrap_err();
        assert!(err.message.contains("traversal"));
    }

    #[test]
    fn inspect_dependencies_returns_all_expected_entries() {
        let report = inspect_dependencies(None);
        assert_eq!(report.dependencies.len(), 3);
        assert_eq!(report.capabilities.len(), 3);
        assert!(report.capabilities[0].available);
        assert!(report.capabilities[1].available);
        assert_eq!(
            report.capabilities[2].available,
            cfg!(feature = "impersonate")
        );
    }

    #[test]
    fn managed_qbittorrent_discovery_finds_app_private_macos_and_linux_installs() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let env = std::collections::HashMap::new();

        // macOS managed app bundle
        let mac_bin = home
            .join(".config")
            .join("retrofetch")
            .join("qbittorrent")
            .join("app")
            .join("qBittorrent.app")
            .join("Contents")
            .join("MacOS")
            .join("qbittorrent");
        fs::create_dir_all(mac_bin.parent().unwrap()).unwrap();
        fs::write(&mac_bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mac_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let found_mac =
            crate::qbittorrent::discover_qbittorrent_with(None, &env, "darwin", home).unwrap();
        assert_eq!(found_mac, Some(fs::canonicalize(&mac_bin).unwrap()));

        // Linux managed AppImage
        let linux_bin = home
            .join(".config")
            .join("retrofetch")
            .join("qbittorrent")
            .join("bin")
            .join("qbittorrent-5.2.3_x86_64.AppImage");
        fs::create_dir_all(linux_bin.parent().unwrap()).unwrap();
        fs::write(&linux_bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&linux_bin, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let found_linux =
            crate::qbittorrent::discover_qbittorrent_with(None, &env, "linux", home).unwrap();
        assert_eq!(found_linux, Some(fs::canonicalize(&linux_bin).unwrap()));
    }
}
