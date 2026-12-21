//! Explicit-device, additive Android handheld ROM transfers over ADB.
//! No configuration or package mutations; never overwrites or deletes existing ROMs.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use digest::Digest;
use retrofetch_core::library_audit::{audit_library, collect_library_files};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::Sha256;

const REQUIRED_TOOLS_CHECK: &str = "for c in stat sha256sum df getprop wm pm mktemp mkdir mv rm; do command -v \"$c\" >/dev/null || exit 1; done";

/// An unsafe input or failed ADB operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HandheldError(pub String);

fn check_safe_name(value: &str) -> Result<(), HandheldError> {
    if value.is_empty()
        || value.contains('\\')
        || value.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
    {
        return Err(HandheldError(format!("Unsafe path or serial: '{value}'")));
    }
    Ok(())
}

/// Validate an explicit ADB device serial.
pub fn validate_serial(serial: &str) -> Result<String, HandheldError> {
    if serial.is_empty()
        || serial.contains('\\')
        || serial.starts_with('-')
        || serial
            .chars()
            .any(|c| (c as u32) < 32 || (c as u32) == 127 || c.is_whitespace())
    {
        return Err(HandheldError(
            "Supply one explicit ADB serial (see adb devices).".to_string(),
        ));
    }
    Ok(serial.to_string())
}

/// Validate an Android shared storage ROMs destination path.
pub fn validate_destination(dest: &str) -> Result<String, HandheldError> {
    check_safe_name(dest)?;
    let parts: Vec<&str> = dest.split('/').collect();
    if parts.len() < 4
        || !parts[0].is_empty()
        || parts[1] != "storage"
        || parts[1..].iter().any(|p| matches!(*p, "" | "." | ".."))
    {
        return Err(HandheldError(
            "Destination must be /storage/VOLUME/ROMs[/subdir], without traversal.".to_string(),
        ));
    }
    let roms_idx = if parts.len() >= 4 && parts[2] == "emulated" && parts[3] == "0" {
        4
    } else {
        3
    };
    let valid_volume = !parts[2].is_empty()
        && parts[2]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if parts.len() <= roms_idx || parts[roms_idx] != "ROMs" || !valid_volume {
        return Err(HandheldError(
            "Destination must be inside a shared /storage/VOLUME/ROMs tree.".to_string(),
        ));
    }
    if parts[roms_idx + 1..]
        .iter()
        .any(|p| p.to_lowercase() == "android")
    {
        return Err(HandheldError(
            "Android configuration/data paths are not transfer destinations.".to_string(),
        ));
    }
    Ok(dest.to_string())
}

/// Validate that the requested headroom in GiB is finite and nonnegative.
pub fn validate_headroom(headroom_gb: f64) -> Result<f64, HandheldError> {
    if !headroom_gb.is_finite() || headroom_gb < 0.0 {
        return Err(HandheldError(
            "--headroom-gib must be finite and nonnegative.".to_string(),
        ));
    }
    Ok(headroom_gb)
}

/// Strict POSIX single-quoting for shell arguments.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn shell_join(args: &[&str]) -> String {
    args.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn posix_join(base: &str, segment: &str) -> String {
    if base == "/" {
        format!("/{segment}")
    } else if base.ends_with('/') {
        format!("{base}{segment}")
    } else {
        format!("{base}/{segment}")
    }
}

fn posix_parent(path: &str) -> &str {
    match path.rfind('/') {
        None | Some(0) => "/",
        Some(idx) => &path[..idx],
    }
}

fn posix_file_name(path: &str) -> &str {
    match path.rfind('/') {
        None => path,
        Some(idx) => &path[idx + 1..],
    }
}

fn posix_is_relative_to(path: &str, base: &str) -> bool {
    if path == base {
        return true;
    }
    if base == "/" {
        return path.starts_with('/');
    }
    path.strip_prefix(base)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn volume_of_destination(dest: &str) -> String {
    let parts: Vec<&str> = dest.split('/').collect();
    if parts.get(2) == Some(&"emulated") && parts.get(3) == Some(&"0") {
        "/storage/emulated/0".to_string()
    } else {
        format!("/storage/{}", parts[2])
    }
}

fn headroom_gib_to_bytes_ceil(headroom_gb: f64) -> u64 {
    if headroom_gb <= 0.0 {
        return 0;
    }
    let bits = headroom_gb.to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac_bits = bits & 0x000f_ffff_ffff_ffff;
    if exp_bits == 0 {
        return 1;
    }
    let mantissa = (1u128 << 52) | (frac_bits as u128);
    let exp = exp_bits - 1023 - 52 + 30;
    if exp >= 0 {
        let shift = exp as u32;
        if shift >= 64 {
            return u64::MAX;
        }
        mantissa
            .checked_shl(shift)
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(u64::MAX)
    } else {
        let shift = (-exp) as u32;
        if shift >= 128 {
            return 1;
        }
        let mask = (1u128 << shift) - 1;
        let ceil_val = (mantissa + mask) >> shift;
        u64::try_from(ceil_val).unwrap_or(u64::MAX)
    }
}

fn make_absolute_lexical(path: &Path) -> Result<PathBuf, HandheldError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| HandheldError(format!("Cannot read library: {e}")))?
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn sha256_file(path: &Path) -> Result<String, HandheldError> {
    let file = File::open(path)
        .map_err(|e| HandheldError(format!("Cannot read {}: {e}", path.display())))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|e| HandheldError(format!("Cannot read {}: {e}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_temp_name(name: &str) -> bool {
    name.strip_prefix(".retrofetch-").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn verify_device_listing(output: &str, serial: &str) -> Result<(), HandheldError> {
    let matches: Vec<Vec<&str>> = output
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|row| row.first().copied() == Some(serial))
        .collect();
    if matches.len() != 1 || matches[0].get(1).copied() != Some("device") {
        return Err(HandheldError(format!(
            "Device '{serial}' must appear exactly once as authorized 'device' in adb devices."
        )));
    }
    Ok(())
}

/// Device volume capacity metadata returned by `df -k`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeSpace {
    pub path: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

/// The only device boundary; all remote shell arguments are strictly quoted.
#[derive(Debug, Clone)]
pub struct AdbClient {
    serial: String,
}

impl AdbClient {
    /// Validate `serial`, verify it appears exactly once as an authorized `device` in
    /// `adb devices -l`, and check that required shell utilities exist on the device.
    pub fn new(serial: &str) -> Result<Self, HandheldError> {
        let serial = validate_serial(serial)?;
        let listing = Self::run_raw(&["devices", "-l"])?;
        verify_device_listing(&listing, &serial)?;
        let client = Self { serial };
        client.shell(REQUIRED_TOOLS_CHECK)?;
        Ok(client)
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    fn run_raw(args: &[&str]) -> Result<String, HandheldError> {
        let adb_bin = crate::deps::resolve_adb_binary().unwrap_or_else(|| PathBuf::from("adb"));
        let output = Command::new(adb_bin).args(args).output().map_err(|e| {
            HandheldError(format!(
                "ADB failed; check device authorization, connection and commands: {e}"
            ))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            };
            return Err(HandheldError(format!(
                "ADB failed; check device authorization, connection and commands: {detail}"
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub fn run(&self, args: &[&str]) -> Result<String, HandheldError> {
        Self::run_raw(args)
    }

    pub fn shell(&self, script: &str) -> Result<String, HandheldError> {
        self.run(&["-s", &self.serial, "shell", script])
    }

    pub fn command(&self, args: &[&str]) -> Result<String, HandheldError> {
        self.shell(&shell_join(args))
    }

    pub fn kind(&self, path: &str) -> Result<String, HandheldError> {
        let q = shell_quote(path);
        let script = format!(
            "if [ -L {q} ]; then echo link; elif [ -d {q} ]; then echo dir; \
             elif [ -f {q} ]; then echo file; elif [ -e {q} ]; then echo other; \
             else echo missing; fi"
        );
        Ok(self.shell(&script)?.trim().to_string())
    }

    pub fn children(&self, path: &str) -> Result<Vec<String>, HandheldError> {
        let q = shell_quote(path);
        let script = format!(
            "[ -r {q} ] && [ -x {q} ] || exit 1; \
             for p in {q}/* {q}/.[!.]* {q}/..?*; do \
             [ -e \"$p\" ] || [ -L \"$p\" ] || continue; \
             printf '%s\\0' \"${{p##*/}}\"; done"
        );
        let output = self.shell(&script)?;
        Ok(output
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Reject links, non-directories, and case aliases at every existing ancestor.
    pub fn check_path(&self, path: &str, directory: bool) -> Result<String, HandheldError> {
        let mut parent = "/".to_string();
        for part in path
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
        {
            check_safe_name(part)?;
            let names = self.children(&parent)?;
            let folded = part.to_lowercase();
            if names
                .iter()
                .any(|name| name != part && name.to_lowercase() == folded)
            {
                return Err(HandheldError(format!(
                    "Case collision at {}",
                    posix_join(&parent, part)
                )));
            }
            parent = posix_join(&parent, part);
            let kind = self.kind(&parent)?;
            if kind == "missing" {
                return Ok(kind);
            }
            let expected = if parent != path || directory {
                "dir"
            } else {
                "file"
            };
            if kind != expected {
                return Err(HandheldError(format!(
                    "Unsafe remote path {parent}: expected {expected}, found {kind}"
                )));
            }
        }
        Ok(if directory { "dir" } else { "file" }.to_string())
    }

    pub fn fingerprint(&self, path: &str) -> Result<(u64, String), HandheldError> {
        let size_raw = self.command(&["stat", "-c", "%s", path])?;
        let hash_raw = self.command(&["sha256sum", path])?;
        let size: i64 = size_raw
            .trim()
            .parse()
            .map_err(|_| HandheldError(format!("Cannot read device size/hash: {path}")))?;
        let digest = hash_raw
            .split_whitespace()
            .next()
            .ok_or_else(|| HandheldError(format!("Cannot read device size/hash: {path}")))?;
        if size < 0 || !is_valid_sha256_hex(digest) {
            return Err(HandheldError(format!(
                "Invalid size/hash from device: {path}"
            )));
        }
        Ok((size as u64, digest.to_lowercase()))
    }

    pub fn space(&self, volume: &str) -> Result<VolumeSpace, HandheldError> {
        let output = self.command(&["df", "-k", volume])?;
        let last_line = output
            .lines()
            .last()
            .ok_or_else(|| HandheldError(format!("Cannot parse device free space for {volume}")))?;
        let fields: Vec<&str> = last_line.split_whitespace().collect();
        if fields.len() < 5 {
            return Err(HandheldError(format!(
                "Cannot parse device free space for {volume}"
            )));
        }
        let total_kb: i64 = fields[fields.len() - 5]
            .parse()
            .map_err(|_| HandheldError(format!("Cannot parse device free space for {volume}")))?;
        let free_kb: i64 = fields[fields.len() - 3]
            .parse()
            .map_err(|_| HandheldError(format!("Cannot parse device free space for {volume}")))?;
        if total_kb <= 0 || free_kb < 0 || free_kb > total_kb {
            return Err(HandheldError(format!(
                "Cannot parse device free space for {volume}"
            )));
        }
        let total_bytes = (total_kb as u64)
            .checked_mul(1024)
            .ok_or_else(|| HandheldError(format!("Cannot parse device free space for {volume}")))?;
        let free_bytes = (free_kb as u64)
            .checked_mul(1024)
            .ok_or_else(|| HandheldError(format!("Cannot parse device free space for {volume}")))?;
        Ok(VolumeSpace {
            path: volume.to_string(),
            total_bytes,
            free_bytes,
        })
    }

    pub fn push(&self, source: &Path, destination: &str) -> Result<(), HandheldError> {
        let source_str = source.to_string_lossy();
        self.run(&["-s", &self.serial, "push", &source_str, destination])?;
        Ok(())
    }
}

fn ensure_library_dir(path: &Path) -> Result<PathBuf, HandheldError> {
    let abs_path = make_absolute_lexical(path)?;
    let is_symlink = fs::symlink_metadata(&abs_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if !is_symlink && !abs_path.is_dir() {
        return Err(HandheldError(format!(
            "Library root is not a directory: {}",
            abs_path.display()
        )));
    }
    Ok(abs_path)
}

/// Audit a local ROM library directory and return the JSON readiness report.
pub fn audit_local_library(path: &Path) -> Result<Value, HandheldError> {
    let abs_path = ensure_library_dir(path)?;
    collect_library_files(&abs_path).map_err(|e| HandheldError(e.to_string()))?;
    let report = audit_library(&abs_path);
    serde_json::to_value(&report).map_err(|e| HandheldError(e.to_string()))
}

/// Read model, Android version, display metrics, shared-volume space, and third-party packages.
pub fn inspect_device(serial: &str) -> Result<Value, HandheldError> {
    let adb = AdbClient::new(serial)?;
    let mut volumes = Vec::new();
    for name in adb.children("/storage")? {
        if name == "self" || name == "emulated" {
            continue;
        }
        let volume = posix_join("/storage", &name);
        if adb.kind(&volume)? == "dir" {
            volumes.push(adb.space(&volume)?);
        }
    }
    let internal = "/storage/emulated/0";
    if adb.kind(internal)? == "dir" {
        volumes.push(adb.space(internal)?);
    }
    let packages_raw = adb.command(&["pm", "list", "packages", "-3"])?;
    let mut packages = Vec::new();
    for line in packages_raw.lines() {
        let Some(pkg) = line.strip_prefix("package:") else {
            return Err(HandheldError(
                "Unexpected package-manager output; check device authorization.".to_string(),
            ));
        };
        packages.push(pkg.to_string());
    }
    packages.sort();

    let model = adb
        .command(&["getprop", "ro.product.model"])?
        .trim()
        .to_string();
    let android = adb
        .command(&["getprop", "ro.build.version.release"])?
        .trim()
        .to_string();
    let display_size = adb.command(&["wm", "size"])?.trim().to_string();
    let display_density = adb.command(&["wm", "density"])?.trim().to_string();

    Ok(json!({
        "serial": adb.serial(),
        "model": model,
        "android": android,
        "display": {
            "size": display_size,
            "density": display_density,
        },
        "volumes": volumes,
        "packages": packages,
    }))
}

#[derive(Debug, Clone, Serialize)]
struct TransferFileEntry {
    path: String,
    size_bytes: u64,
    sha256: String,
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    allocation_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct TransferReport {
    serial: String,
    source: String,
    destination: String,
    apply: bool,
    headroom_bytes: u64,
    planned_bytes: u64,
    planned_allocation_bytes: u64,
    allocation_unit_bytes: u64,
    space: VolumeSpace,
    files: Vec<TransferFileEntry>,
    conflict_count: usize,
    capacity_ok: bool,
    status: String,
}

/// Plan or execute additive size+SHA256 transfers to an Android handheld;
/// never overwrites or deletes existing files.
pub fn transfer_library(
    serial: &str,
    source: &Path,
    destination: &str,
    headroom_gb: f64,
    dry_run: bool,
) -> Result<Value, HandheldError> {
    let target = validate_destination(destination)?;
    let headroom_gb = validate_headroom(headroom_gb)?;
    let adb = AdbClient::new(serial)?;
    let apply = !dry_run;

    let volume = volume_of_destination(&target);
    if adb.check_path(&volume, true)? != "dir" {
        return Err(HandheldError(format!(
            "Shared volume is not mounted: {volume}"
        )));
    }
    adb.check_path(&target, true)?;

    let abs_source = ensure_library_dir(source)?;
    let files = collect_library_files(&abs_source).map_err(|e| HandheldError(e.to_string()))?;
    let root = fs::canonicalize(&abs_source)
        .map_err(|e| HandheldError(format!("Cannot read library: {e}")))?;

    let reserve = headroom_gib_to_bytes_ceil(headroom_gb);
    let mut entries = Vec::with_capacity(files.len());
    for path in &files {
        let rel_path = path
            .strip_prefix(&root)
            .map_err(|e| HandheldError(format!("Cannot compute relative path: {e}")))?;
        let relative = rel_path
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        let remote = posix_join(&target, &relative);
        let size = fs::metadata(path)
            .map_err(|e| HandheldError(format!("Cannot read {}: {e}", path.display())))?
            .len();
        let digest = sha256_file(path)?;
        let kind = adb.check_path(&remote, false)?;
        let action = if kind == "missing" {
            "copy"
        } else if adb.fingerprint(&remote)? == (size, digest.clone()) {
            "skip"
        } else {
            "conflict"
        };
        entries.push(TransferFileEntry {
            path: relative,
            size_bytes: size,
            sha256: digest,
            action: action.to_string(),
            allocation_bytes: None,
        });
    }

    let capacity = adb.space(&volume)?;
    let raw_unit: i64 = adb
        .command(&["stat", "-f", "-c", "%S", &volume])?
        .trim()
        .parse()
        .map_err(|_| {
            HandheldError("Device reported an invalid filesystem allocation unit.".to_string())
        })?;
    if raw_unit <= 0 {
        return Err(HandheldError(
            "Device reported an invalid filesystem allocation unit.".to_string(),
        ));
    }
    let unit = (raw_unit as u64).max(4096);

    let mut missing_dirs: BTreeSet<String> = BTreeSet::new();
    for item in &mut entries {
        if item.action != "copy" {
            continue;
        }
        // Reserve rounded file data plus temp/final directory-entry growth.
        let blocks = item.size_bytes.div_ceil(unit).saturating_add(2);
        item.allocation_bytes = Some(blocks.saturating_mul(unit));
        let remote = posix_join(&target, &item.path);
        let mut parent = posix_parent(&remote).to_string();
        while parent != volume && parent != "/" {
            if adb.kind(&parent)? == "missing" {
                missing_dirs.insert(parent.clone());
            }
            parent = posix_parent(&parent).to_string();
        }
    }

    let additions: u64 = entries
        .iter()
        .filter(|i| i.action == "copy")
        .map(|i| i.size_bytes)
        .sum();
    // Each new directory may allocate its own contents and grow its parent.
    let dir_overhead = 2u64
        .saturating_mul(unit)
        .saturating_mul(missing_dirs.len() as u64);
    let allocated: u64 = entries
        .iter()
        .filter_map(|i| i.allocation_bytes)
        .fold(0u64, u64::saturating_add)
        .saturating_add(dir_overhead);
    let conflicts = entries.iter().filter(|i| i.action == "conflict").count();
    let enough = capacity.free_bytes >= allocated && capacity.free_bytes - allocated >= reserve;
    let status = if conflicts > 0 || !enough {
        "blocked"
    } else {
        "planned"
    };

    let mut report = TransferReport {
        serial: adb.serial().to_string(),
        source: root.to_string_lossy().into_owned(),
        destination: target.clone(),
        apply,
        headroom_bytes: reserve,
        planned_bytes: additions,
        planned_allocation_bytes: allocated,
        allocation_unit_bytes: unit,
        space: capacity,
        files: entries,
        conflict_count: conflicts,
        capacity_ok: enough,
        status: status.to_string(),
    };

    if !apply || report.status == "blocked" {
        return serde_json::to_value(&report).map_err(|e| HandheldError(e.to_string()));
    }

    for item in &mut report.files {
        if item.action != "copy" {
            continue;
        }
        let local = root.join(&item.path);
        let remote = posix_join(&target, &item.path);
        let expected = (item.size_bytes, item.sha256.clone());

        // Revalidate source and target immediately before each mutation.
        let local_meta = fs::symlink_metadata(&local);
        let source_ok = match local_meta {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                meta.len() == expected.0
                    && sha256_file(&local).is_ok_and(|digest| digest == expected.1)
            }
            _ => false,
        };
        if !source_ok {
            return Err(HandheldError(format!(
                "Source changed since planning: {}",
                local.display()
            )));
        }
        if adb.check_path(&remote, false)? != "missing" {
            return Err(HandheldError(format!(
                "Target appeared since planning; rerun safely: {remote}"
            )));
        }

        let mut missing_ancestors = 0u64;
        for dir in &missing_dirs {
            if posix_is_relative_to(&remote, dir) && adb.kind(dir)? == "missing" {
                missing_ancestors += 1;
            }
        }
        let directory_bytes = 2u64.saturating_mul(unit).saturating_mul(missing_ancestors);
        let item_alloc = item.allocation_bytes.unwrap_or(0);
        let current_free = adb.space(&volume)?.free_bytes;
        if current_free
            < item_alloc
                .saturating_add(directory_bytes)
                .saturating_add(reserve)
        {
            return Err(HandheldError(
                "Device space changed; requested headroom would be exceeded.".to_string(),
            ));
        }

        let remote_parent = posix_parent(&remote);
        if directory_bytes > 0 {
            adb.command(&["mkdir", "-p", remote_parent])?;
        }
        adb.check_path(remote_parent, true)?;

        let template = posix_join(remote_parent, ".retrofetch-XXXXXXXXXXXX");
        let temp = adb.command(&["mktemp", &template])?.trim().to_string();
        if posix_parent(&temp) != remote_parent || !is_valid_temp_name(posix_file_name(&temp)) {
            return Err(HandheldError(
                "Device mktemp returned an unsafe path; refusing to touch it.".to_string(),
            ));
        }

        let transfer_result = (|| -> Result<(), HandheldError> {
            let free_now = adb.space(&volume)?.free_bytes;
            if free_now < item_alloc.saturating_add(reserve) {
                return Err(HandheldError(
                    "Device space changed; requested headroom would be exceeded.".to_string(),
                ));
            }
            adb.push(&local, &temp)?;
            adb.check_path(&temp, false)?;
            if adb.fingerprint(&temp)? != expected {
                return Err(HandheldError(format!(
                    "Transferred bytes failed SHA256/size verification: {remote}"
                )));
            }
            if adb.check_path(&remote, false)? != "missing" {
                return Err(HandheldError(format!(
                    "Target appeared during transfer; refusing to replace it: {remote}"
                )));
            }
            adb.command(&["mv", "-n", &temp, &remote])?;
            if adb.kind(&temp)? != "missing" {
                return Err(HandheldError(format!(
                    "No-clobber publication refused; target preserved: {remote}"
                )));
            }
            adb.check_path(&remote, false)?;
            if adb.fingerprint(&remote)? != expected {
                return Err(HandheldError(format!(
                    "Published file verification failed; preserved for inspection: {remote}"
                )));
            }
            Ok(())
        })();

        let cleanup_result = adb.command(&["rm", "-f", &temp]);
        match (transfer_result, cleanup_result) {
            (Err(err), _) => return Err(err),
            (Ok(()), Err(err)) => return Err(err),
            (Ok(()), Ok(_)) => {}
        }

        item.action = "copied".to_string();
    }

    report.status = "complete".to_string();
    serde_json::to_value(&report).map_err(|e| HandheldError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_validation_matches_app_cases() {
        assert_eq!(
            validate_serial("-bad").unwrap_err().0,
            "Supply one explicit ADB serial (see adb devices)."
        );
        assert_eq!(
            validate_serial("").unwrap_err().0,
            "Supply one explicit ADB serial (see adb devices)."
        );
        assert_eq!(
            validate_serial("has space").unwrap_err().0,
            "Supply one explicit ADB serial (see adb devices)."
        );
        assert_eq!(
            validate_serial("bad\\serial").unwrap_err().0,
            "Supply one explicit ADB serial (see adb devices)."
        );
        assert_eq!(
            validate_serial("bad\nserial").unwrap_err().0,
            "Supply one explicit ADB serial (see adb devices)."
        );
        assert_eq!(
            validate_serial("bad\x7fserial").unwrap_err().0,
            "Supply one explicit ADB serial (see adb devices)."
        );
        assert_eq!(validate_serial("FAKE123").unwrap(), "FAKE123");
        assert_eq!(
            validate_serial("192.168.1.10:5555").unwrap(),
            "192.168.1.10:5555"
        );
    }

    #[test]
    fn destination_validation_matches_app_cases() {
        assert_eq!(
            validate_destination("/etc/passwd").unwrap_err().0,
            "Destination must be /storage/VOLUME/ROMs[/subdir], without traversal."
        );
        assert_eq!(
            validate_destination("/storage/CARD/ROMs/../Android/data")
                .unwrap_err()
                .0,
            "Destination must be /storage/VOLUME/ROMs[/subdir], without traversal."
        );
        assert_eq!(
            validate_destination("/storage/CARD/ROMs//a").unwrap_err().0,
            "Destination must be /storage/VOLUME/ROMs[/subdir], without traversal."
        );
        assert_eq!(
            validate_destination("/storage/CARD/Downloads")
                .unwrap_err()
                .0,
            "Destination must be inside a shared /storage/VOLUME/ROMs tree."
        );
        assert_eq!(
            validate_destination("/storage/CARD.BAD/ROMs")
                .unwrap_err()
                .0,
            "Destination must be inside a shared /storage/VOLUME/ROMs tree."
        );
        assert_eq!(
            validate_destination("/storage/CARD/ROMs/Android/data")
                .unwrap_err()
                .0,
            "Android configuration/data paths are not transfer destinations."
        );
        assert!(validate_destination("/storage/CARD/ROMs/a\nxx").is_err());

        assert_eq!(
            validate_destination("/storage/emulated/0/ROMs").unwrap(),
            "/storage/emulated/0/ROMs"
        );
        assert_eq!(
            validate_destination("/storage/CARD_UUID/ROMs/psx").unwrap(),
            "/storage/CARD_UUID/ROMs/psx"
        );
    }

    #[test]
    fn headroom_validation_matches_app_cases() {
        assert_eq!(
            validate_headroom(-1.0).unwrap_err().0,
            "--headroom-gib must be finite and nonnegative."
        );
        assert_eq!(
            validate_headroom(f64::NAN).unwrap_err().0,
            "--headroom-gib must be finite and nonnegative."
        );
        assert_eq!(
            validate_headroom(f64::INFINITY).unwrap_err().0,
            "--headroom-gib must be finite and nonnegative."
        );
        assert_eq!(validate_headroom(0.0).unwrap(), 0.0);
        assert_eq!(validate_headroom(5.0).unwrap(), 5.0);
        assert_eq!(headroom_gib_to_bytes_ceil(0.0), 0);
        assert_eq!(headroom_gib_to_bytes_ceil(5.0), 5 * 1024 * 1024 * 1024);
    }

    #[test]
    fn shell_quote_is_strict_posix() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(
            shell_quote("a'$(touch HACKED); title.rom"),
            "'a'\\''$(touch HACKED); title.rom'"
        );
    }

    #[test]
    fn verify_device_listing_rejects_unauthorized_and_duplicates() {
        for listing in [
            "List of devices attached\nSERIAL offline\n",
            "List of devices attached\nSERIAL unauthorized\n",
            "List of devices attached\nSERIAL device\nSERIAL device\n",
            "List of devices attached\nOTHER device\n",
            "List of devices attached\n",
        ] {
            assert_eq!(
                verify_device_listing(listing, "SERIAL").unwrap_err().0,
                "Device 'SERIAL' must appear exactly once as authorized 'device' in adb devices."
            );
        }
        assert!(
            verify_device_listing(
                "List of devices attached\nSERIAL device usb:1-1 product:odin model:Odin2\n",
                "SERIAL"
            )
            .is_ok()
        );
    }

    #[test]
    fn audit_local_library_json_parity() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let missing = base.join("prepared-ROMs");
        let err = audit_local_library(&missing).unwrap_err();
        assert_eq!(
            err.0,
            format!("Library root is not a directory: {}", missing.display())
        );

        let clean_lib = base.join("clean");
        fs::create_dir_all(clean_lib.join("nes")).unwrap();
        fs::write(
            clean_lib.join("nes/Super Mario Bros. (World).nes"),
            b"test-data",
        )
        .unwrap();
        let clean_json = audit_local_library(&clean_lib).unwrap();
        assert_eq!(clean_json["file_count"], 1);
        assert_eq!(clean_json["total_bytes"], 9);
        assert_eq!(clean_json["error_count"], 0);
        assert_eq!(clean_json["warning_count"], 0);
        assert_eq!(clean_json["issues"], json!([]));

        let bad_lib = base.join("bad");
        fs::create_dir_all(bad_lib.join("psx")).unwrap();
        let cue = "FILE \"Game (USA).bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n";
        fs::write(bad_lib.join("psx/Game (USA).cue"), cue).unwrap();
        let bad_json = audit_local_library(&bad_lib).unwrap();
        assert_eq!(bad_json["file_count"], 1);
        assert_eq!(bad_json["total_bytes"], cue.len() as u64);
        assert_eq!(bad_json["error_count"], 1);
        assert_eq!(bad_json["warning_count"], 0);
        assert_eq!(bad_json["issues"][0]["severity"], "error");
        assert_eq!(bad_json["issues"][0]["code"], "missing_reference");
        assert_eq!(bad_json["issues"][0]["path"], "psx/Game (USA).cue");
        assert_eq!(
            bad_json["issues"][0]["detail"],
            "Line 1: Missing regular file (paths are case-sensitive): Game (USA).bin"
        );
    }
}
