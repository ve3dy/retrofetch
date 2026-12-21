//! Safe archive extraction for `.zip`, `.7z`, `.tar*`, and `.rar`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use sevenz_rust2::{ArchiveEntry, ArchiveReader, Password, safe_join};
use tempfile::Builder as TempDirBuilder;
use zip::ZipArchive;

use crate::fs_util::ensure_contained;
use crate::sanitize::sanitize_filename;

/// Default maximum total uncompressed bytes extracted from a single archive (16 GiB).
pub const DEFAULT_MAX_EXTRACT_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const COPY_BUF_SIZE: usize = 1024 * 1024;

const IGNORABLE_SUFFIXES: &[&str] = &[".txt", ".nfo", ".md", ".diz", ".sfv", ".ds_store"];
const TAR_COMPRESSION_SUFFIXES: &[&str] = &[".gz", ".bz2", ".xz", ".zst", ".lz", ".lzma"];
const TAR_SHORT_SUFFIXES: &[&str] = &[".tgz", ".tbz2", ".txz"];

#[derive(Debug, thiserror::Error)]
pub enum ExtractionError {
    #[error("{0}")]
    Message(String),
    #[error("I/O error during extraction: {0}")]
    Io(#[from] io::Error),
}

impl ExtractionError {
    fn msg(s: impl Into<String>) -> Self {
        Self::Message(s.into())
    }
}

fn is_ignorable(name: &str) -> bool {
    let lc = name.to_ascii_lowercase();
    if IGNORABLE_SUFFIXES.iter().any(|s| lc.ends_with(s)) {
        return true;
    }
    let base = lc.rsplit(['/', '\\']).next().unwrap_or(&lc);
    matches!(base, "readme" | "license")
}

fn validate_member_path(name: &str) -> Result<(), ExtractionError> {
    if name.is_empty() || name.contains('\0') {
        return Err(ExtractionError::msg(format!(
            "unsafe archive member path: {name:?}"
        )));
    }
    let normalized = name.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if normalized.starts_with('/') || has_drive {
        return Err(ExtractionError::msg(format!(
            "unsafe absolute archive member path: {name:?}"
        )));
    }
    if normalized.split('/').any(|part| part == "..") {
        return Err(ExtractionError::msg(format!(
            "unsafe traversal archive member path: {name:?}"
        )));
    }
    Ok(())
}

fn member_basename(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

fn unique_target(dest: &Path, safe_name: &str, used: &mut HashSet<PathBuf>) -> PathBuf {
    let candidate = dest.join(safe_name);
    if !used.contains(&candidate) && !candidate.exists() {
        used.insert(candidate.clone());
        return candidate;
    }
    let stem = candidate
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("_")
        .to_string();
    let suffix = candidate
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let mut counter: u64 = 1;
    loop {
        let alt = dest.join(format!("{stem}_{counter}{suffix}"));
        if !used.contains(&alt) && !alt.exists() {
            used.insert(alt.clone());
            return alt;
        }
        counter += 1;
    }
}

fn cleanup_partial(files: &[PathBuf]) {
    for path in files {
        let _ = fs::remove_file(path);
    }
}

fn copy_with_budget<R: Read + ?Sized, W: Write>(
    src: &mut R,
    dst: &mut W,
    total_written: &mut u64,
    max_bytes: u64,
    member_name: &str,
) -> Result<(), ExtractionError> {
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        *total_written = total_written.saturating_add(n as u64);
        if *total_written > max_bytes {
            return Err(ExtractionError::msg(format!(
                "archive exceeds maximum extracted size ({max_bytes} bytes) at {member_name}"
            )));
        }
        dst.write_all(&buf[..n])?;
    }
    Ok(())
}

fn collect_lowercase_suffixes(path: &Path) -> Vec<String> {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let trimmed = name.trim_start_matches('.');
    let mut parts = trimmed.split('.');
    let _first = parts.next();
    parts
        .map(|p| format!(".{}", p.to_ascii_lowercase()))
        .collect()
}

fn is_tar_suffixes(suffixes: &[String]) -> bool {
    let Some(last) = suffixes.last().map(String::as_str) else {
        return false;
    };
    if last == ".tar" || TAR_SHORT_SUFFIXES.contains(&last) {
        return true;
    }
    suffixes.len() >= 2
        && suffixes[suffixes.len() - 2] == ".tar"
        && TAR_COMPRESSION_SUFFIXES.contains(&last)
}

pub fn is_archive(path: &Path) -> bool {
    let suffixes = collect_lowercase_suffixes(path);
    let Some(last) = suffixes.last().map(String::as_str) else {
        return false;
    };
    matches!(last, ".zip" | ".7z" | ".rar") || is_tar_suffixes(&suffixes)
}

fn extract_zip(
    archive: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<Vec<PathBuf>, ExtractionError> {
    fs::create_dir_all(dest)?;
    let file = File::open(archive)?;
    let mut zf = ZipArchive::new(file)
        .map_err(|e| ExtractionError::msg(format!("invalid zip archive: {e}")))?;

    let mut out: Vec<PathBuf> = Vec::new();
    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut total_written: u64 = 0;

    let result: Result<(), ExtractionError> = (|| {
        for idx in 0..zf.len() {
            let mut entry = zf.by_index(idx).map_err(|e| {
                ExtractionError::msg(format!("failed reading zip entry {idx}: {e}"))
            })?;
            if entry.is_dir() {
                continue;
            }
            let name = entry
                .name()
                .map_err(|e| ExtractionError::msg(format!("unsafe zip member name: {e}")))?
                .into_owned();
            validate_member_path(&name)?;
            if entry.enclosed_name().is_none() {
                return Err(ExtractionError::msg(format!(
                    "unsafe traversal archive member path: {name:?}"
                )));
            }
            let is_unix_symlink = entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170000) == 0o120000);
            if entry.is_symlink() || is_unix_symlink {
                return Err(ExtractionError::msg(format!(
                    "unsafe symlink in archive: {name}"
                )));
            }
            if is_ignorable(&name) {
                continue;
            }
            let safe_name = sanitize_filename(member_basename(&name), "_");
            let target = unique_target(dest, &safe_name, &mut used);
            let mut dst = File::create(&target)?;
            out.push(target);
            copy_with_budget(&mut entry, &mut dst, &mut total_written, max_bytes, &name)?;
        }
        Ok(())
    })();

    if let Err(err) = result {
        cleanup_partial(&out);
        return Err(err);
    }
    Ok(out)
}

fn is_7z_symlink(entry: &ArchiveEntry) -> bool {
    if !entry.has_windows_attributes {
        return false;
    }
    let attrs = entry.windows_attributes;
    let unix_mode = (attrs >> 16) & 0o170000;
    let is_posix_symlink = unix_mode == 0o120000;
    let is_windows_reparse = (attrs & 0x0400) != 0;
    is_posix_symlink || is_windows_reparse
}

fn extract_7z(
    archive: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<Vec<PathBuf>, ExtractionError> {
    fs::create_dir_all(dest)?;
    let mut reader = ArchiveReader::open(archive, Password::empty())
        .map_err(|e| ExtractionError::msg(format!("invalid 7z archive: {e}")))?;

    // Pre-validate every member before writing anything to disk.
    let stage = TempDirBuilder::new()
        .prefix("retrofetch-7z-")
        .tempdir_in(dest)?;
    for entry in &reader.archive().files {
        let name = entry.name();
        validate_member_path(name)?;
        if is_7z_symlink(entry) {
            return Err(ExtractionError::msg(format!(
                "unsafe symlink in archive: {name}"
            )));
        }
        if safe_join(stage.path(), name).is_err() {
            return Err(ExtractionError::msg(format!(
                "unsafe traversal archive member path: {name:?}"
            )));
        }
    }

    let mut out: Vec<PathBuf> = Vec::new();
    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut total_written: u64 = 0;
    let mut first_error: Option<ExtractionError> = None;

    let res = reader.for_each_entries(|entry, data| {
        if entry.is_directory() || !entry.has_stream() {
            return Ok(true);
        }
        let name = entry.name();
        if is_ignorable(name) {
            return Ok(true);
        }
        let safe_name = sanitize_filename(member_basename(name), "_");
        let target = unique_target(dest, &safe_name, &mut used);
        let mut dst = match File::create(&target) {
            Ok(f) => f,
            Err(err) => {
                first_error = Some(ExtractionError::Io(err));
                return Ok(false);
            }
        };
        out.push(target);
        if let Err(err) = copy_with_budget(data, &mut dst, &mut total_written, max_bytes, name) {
            first_error = Some(err);
            return Ok(false);
        }
        Ok(true)
    });

    if let Some(err) = first_error {
        cleanup_partial(&out);
        return Err(err);
    }
    if let Err(err) = res {
        cleanup_partial(&out);
        return Err(ExtractionError::msg(format!("7z extraction failed: {err}")));
    }
    Ok(out)
}

fn extract_tar_reader<R: Read>(
    reader: R,
    dest: &Path,
    max_bytes: u64,
) -> Result<Vec<PathBuf>, ExtractionError> {
    fs::create_dir_all(dest)?;
    let mut archive = tar::Archive::new(reader);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut total_written: u64 = 0;

    let result: Result<(), ExtractionError> = (|| {
        let entries = archive
            .entries()
            .map_err(|e| ExtractionError::msg(format!("invalid tar archive: {e}")))?;
        for entry_res in entries {
            let mut entry = entry_res
                .map_err(|e| ExtractionError::msg(format!("failed reading tar entry: {e}")))?;
            let entry_type = entry.header().entry_type();
            if entry_type.is_dir() {
                continue;
            }
            let raw_bytes = entry.path_bytes();
            let name = String::from_utf8_lossy(&raw_bytes).into_owned();
            validate_member_path(&name)?;
            if entry_type.is_symlink() || entry_type.is_hard_link() {
                return Err(ExtractionError::msg(format!(
                    "unsafe link in archive: {name}"
                )));
            }
            if !entry_type.is_file() {
                continue;
            }
            if is_ignorable(&name) {
                continue;
            }
            let safe_name = sanitize_filename(member_basename(&name), "_");
            let target = unique_target(dest, &safe_name, &mut used);
            let mut dst = File::create(&target)?;
            out.push(target);
            copy_with_budget(&mut entry, &mut dst, &mut total_written, max_bytes, &name)?;
        }
        Ok(())
    })();

    if let Err(err) = result {
        cleanup_partial(&out);
        return Err(err);
    }
    Ok(out)
}

fn extract_tar(
    archive: &Path,
    dest: &Path,
    suffixes: &[String],
    max_bytes: u64,
) -> Result<Vec<PathBuf>, ExtractionError> {
    let file = File::open(archive)?;
    let last = suffixes.last().map(String::as_str).unwrap_or("");
    match last {
        ".tar" => extract_tar_reader(file, dest, max_bytes),
        ".gz" | ".tgz" => extract_tar_reader(GzDecoder::new(file), dest, max_bytes),
        ".bz2" | ".tbz2" => extract_tar_reader(BzDecoder::new(file), dest, max_bytes),
        ".xz" | ".txz" => extract_tar_reader(XzReader::new(file, true), dest, max_bytes),
        other => Err(ExtractionError::msg(format!(
            "unsupported tar compression: {other}"
        ))),
    }
}

fn run_rar_tool(archive: &Path, stage: &Path) -> Result<(), ExtractionError> {
    let abs_archive = fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf());
    let stage_str = stage.to_string_lossy().into_owned();
    let archive_str = abs_archive.to_string_lossy().into_owned();

    // Try available external RAR extractors in preference order, always terminating
    // option parsing with `--` before untrusted archive paths.
    let candidates: [(&str, Vec<String>); 4] = [
        (
            "unrar",
            vec![
                "x".into(),
                "-o+".into(),
                "-idq".into(),
                "--".into(),
                archive_str.clone(),
                format!("{stage_str}{}", std::path::MAIN_SEPARATOR),
            ],
        ),
        (
            "unar",
            vec![
                "-force-overwrite".into(),
                "-no-directory".into(),
                "-o".into(),
                stage_str.clone(),
                "--".into(),
                archive_str.clone(),
            ],
        ),
        (
            "bsdtar",
            vec![
                "-xf".into(),
                archive_str.clone(),
                "-C".into(),
                stage_str.clone(),
            ],
        ),
        (
            "7z",
            vec![
                "x".into(),
                "-y".into(),
                format!("-o{stage_str}"),
                "--".into(),
                archive_str,
            ],
        ),
    ];

    let mut last_err: Option<String> = None;
    for (tool, args) in candidates {
        match Command::new(tool).args(&args).output() {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                last_err = Some(format!("{tool} failed: {stderr}"));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                last_err = Some(format!("{tool} error: {err}"));
            }
        }
    }

    Err(ExtractionError::msg(last_err.unwrap_or_else(|| {
        "no RAR extractor found (install unrar, unar, bsdtar, or 7z)".to_string()
    })))
}

fn collect_staged_files(
    stage_root: &Path,
    dir: &Path,
    total_bytes: &mut u64,
    max_bytes: u64,
    files: &mut Vec<PathBuf>,
) -> Result<(), ExtractionError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?.flatten().map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(ExtractionError::msg(format!(
                "unsafe symlink extracted from archive: {}",
                path.display()
            )));
        }
        let contained = ensure_contained(stage_root, &path).map_err(|_| {
            ExtractionError::msg(format!(
                "unsafe extracted path escapes staging dir: {}",
                path.display()
            ))
        })?;
        if meta.file_type().is_dir() {
            collect_staged_files(stage_root, &contained, total_bytes, max_bytes, files)?;
        } else if meta.file_type().is_file() {
            *total_bytes = total_bytes.saturating_add(meta.len());
            if *total_bytes > max_bytes {
                return Err(ExtractionError::msg(format!(
                    "archive exceeds maximum extracted size ({max_bytes} bytes)"
                )));
            }
            files.push(contained);
        }
    }
    Ok(())
}

fn extract_rar(
    archive: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<Vec<PathBuf>, ExtractionError> {
    fs::create_dir_all(dest)?;
    let stage = TempDirBuilder::new()
        .prefix("retrofetch-rar-")
        .tempdir_in(dest)?;
    run_rar_tool(archive, stage.path())?;

    let stage_root = fs::canonicalize(stage.path())?;
    let mut staged_files = Vec::new();
    let mut total_bytes: u64 = 0;
    collect_staged_files(
        &stage_root,
        &stage_root,
        &mut total_bytes,
        max_bytes,
        &mut staged_files,
    )?;

    let mut out: Vec<PathBuf> = Vec::new();
    let mut used: HashSet<PathBuf> = HashSet::new();
    let result: Result<(), ExtractionError> = (|| {
        for src_path in staged_files {
            let rel = src_path
                .strip_prefix(&stage_root)
                .unwrap_or(&src_path)
                .to_string_lossy()
                .into_owned();
            if is_ignorable(&rel) {
                continue;
            }
            let safe_name = sanitize_filename(member_basename(&rel), "_");
            let target = unique_target(dest, &safe_name, &mut used);
            fs::rename(&src_path, &target).or_else(|_| {
                fs::copy(&src_path, &target)?;
                fs::remove_file(&src_path)
            })?;
            out.push(target);
        }
        Ok(())
    })();

    if let Err(err) = result {
        cleanup_partial(&out);
        return Err(err);
    }
    Ok(out)
}

/// Extract an archive into `dest`, enforcing `max_bytes` total uncompressed output.
pub fn extract_archive_with_limit(
    archive: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<Vec<PathBuf>, ExtractionError> {
    if !archive.exists() {
        return Err(ExtractionError::msg(format!(
            "archive not found: {}",
            archive.display()
        )));
    }
    let suffixes = collect_lowercase_suffixes(archive);
    let last = suffixes.last().map(String::as_str).unwrap_or("");
    let files = if last == ".zip" {
        extract_zip(archive, dest, max_bytes)?
    } else if last == ".7z" {
        extract_7z(archive, dest, max_bytes)?
    } else if last == ".rar" {
        extract_rar(archive, dest, max_bytes)?
    } else if is_tar_suffixes(&suffixes) {
        extract_tar(archive, dest, &suffixes, max_bytes)?
    } else {
        return Err(ExtractionError::msg(format!(
            "unsupported archive type: {}",
            archive.extension().and_then(|e| e.to_str()).unwrap_or("")
        )));
    };

    if files.is_empty() {
        let name = archive
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive");
        return Err(ExtractionError::msg(format!(
            "archive had no usable payload: {name}"
        )));
    }
    Ok(files)
}

/// Extract an archive into `dest` using [`DEFAULT_MAX_EXTRACT_BYTES`].
pub fn extract_archive(archive: &Path, dest: &Path) -> Result<Vec<PathBuf>, ExtractionError> {
    extract_archive_with_limit(archive, dest, DEFAULT_MAX_EXTRACT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn is_archive_handles_compound_suffixes() {
        assert!(is_archive(Path::new("game.zip")));
        assert!(is_archive(Path::new("game.7z")));
        assert!(is_archive(Path::new("game.rar")));
        assert!(is_archive(Path::new("game.tar")));
        assert!(is_archive(Path::new("game.tar.gz")));
        assert!(is_archive(Path::new("game.tgz")));
        assert!(is_archive(Path::new("game.tar.xz")));
        assert!(!is_archive(Path::new("game.tar.nes")));
        assert!(!is_archive(Path::new("game.sfc")));
    }

    #[test]
    fn zip_flattens_avoids_collision_and_ignores_docs() {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("pack.zip");
        {
            let f = File::create(&archive).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("a/game.bin", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"first").unwrap();
            zw.start_file("b/game.bin", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"second").unwrap();
            zw.start_file("readme.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"ignored").unwrap();
            zw.finish().unwrap();
        }
        let out_dir = tmp.path().join("out");
        let files = extract_archive(&archive, &out_dir).unwrap();
        assert_eq!(files.len(), 2);
        let names: HashSet<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            HashSet::from(["game.bin".to_string(), "game_1.bin".to_string()])
        );
    }

    #[test]
    fn zip_rejects_traversal_symlink_and_zip_bomb_with_cleanup() {
        let tmp = TempDir::new().unwrap();

        // Traversal + partial cleanup
        let bad_zip = tmp.path().join("slip.zip");
        {
            let f = File::create(&bad_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("good.bin", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"ok").unwrap();
            zw.start_file("../escape.bin", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        let out_dir = tmp.path().join("out_slip");
        let err = extract_archive(&bad_zip, &out_dir).unwrap_err();
        assert!(err.to_string().contains("unsafe"));
        assert!(!out_dir.join("good.bin").exists());

        // Symlink rejection
        let sym_zip = tmp.path().join("sym.zip");
        {
            let f = File::create(&sym_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.add_symlink("link.bin", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            zw.finish().unwrap();
        }
        let err = extract_archive(&sym_zip, &tmp.path().join("out_sym")).unwrap_err();
        assert!(err.to_string().contains("symlink"));

        // Zip-bomb cap
        let big_zip = tmp.path().join("big.zip");
        {
            let f = File::create(&big_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("payload.bin", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(&vec![b'A'; 4096]).unwrap();
            zw.finish().unwrap();
        }
        let out_big = tmp.path().join("out_big");
        let err = extract_archive_with_limit(&big_zip, &out_big, 512).unwrap_err();
        assert!(err.to_string().contains("maximum extracted size"));
        assert!(!out_big.join("payload.bin").exists());
    }

    #[test]
    fn tar_gz_extracts_and_rejects_symlinks() {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("game.tar.gz");
        {
            let f = File::create(&archive).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut builder = tar::Builder::new(gz);
            let data = b"tar-rom";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "sub/game.gba", &data[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = tmp.path().join("out_tar");
        let files = extract_archive(&archive, &out).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "game.gba");
        assert_eq!(fs::read(&files[0]).unwrap(), b"tar-rom");

        // Symlink in tar.gz
        let sym_tar = tmp.path().join("sym.tar.gz");
        {
            let f = File::create(&sym_tar).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut builder = tar::Builder::new(gz);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_link(&mut header, "link.gba", "/etc/passwd")
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let err = extract_archive(&sym_tar, &tmp.path().join("out_sym_tar")).unwrap_err();
        assert!(err.to_string().contains("unsafe link"));
    }

    #[test]
    fn sevenz_extracts_cleanly() {
        // Minimal 7z archive containing `rootdir/nested/sub/rom.sfc` ("snes-rom")
        // and `rootdir/nested/sub/info.nfo` ("ignored").
        const SAMPLE_7Z_HEX: &str = concat!(
            "377abcaf271c0004cb42e7ecb500000000000000160000000000000064921b7c",
            "01000e69676e6f726564736e65732d726f6d00e00143009a5d0000813307ae0f",
            "cf27f08c07b0c3da2ad75864acb378ce54dd9ee3d573949f62318d0ebf29bf58",
            "46710f38b20a2750b877ddd7edd6b93ae59e72548f49868b6b2a8de72abbe96a",
            "2b47d917feb8dd3947442650d9bb8b39aec869629f53d4496bb743c91c428eea2",
            "9d11469dddd41617f81740cd900e977a82b9e0509bf326a5f0eec10ebc495f94",
            "29672b8351ed498aef8c6a58f17b0a20000000000170613010980a200070b010",
            "001212101180c81440000",
        );
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("game.7z");
        fs::write(&archive, hex::decode(SAMPLE_7Z_HEX).unwrap()).unwrap();

        let out_dir = tmp.path().join("out_7z");
        let files = extract_archive(&archive, &out_dir).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "rom.sfc");
        assert_eq!(fs::read(&files[0]).unwrap(), b"snes-rom");
        let entries: Vec<_> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec!["rom.sfc"]);
    }
}
