//! File organizer with content-aware collision handling.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::dat::hash_file;
use crate::sanitize::{REGION_SUFFIX_RE, make_long_path, sanitize_filename_for_dir};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceStatus {
    Placed,
    AlreadyPresent,
}

impl PlaceStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Placed => "placed",
            Self::AlreadyPresent => "already_present",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceResult {
    pub status: PlaceStatus,
    pub final_path: PathBuf,
    pub reason: Option<String>,
}

pub fn safe_target_path(target_dir: &Path, canonical_name: &str) -> PathBuf {
    let safe_name = sanitize_filename_for_dir(canonical_name, Some(target_dir));
    target_dir.join(safe_name)
}

fn move_file(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            fs::remove_file(src)?;
            Ok(())
        }
    }
}

pub fn place_file(
    extracted: &Path,
    target_dir: &Path,
    canonical_name: &str,
) -> io::Result<PlaceResult> {
    fs::create_dir_all(target_dir)?;
    let mut final_path = safe_target_path(target_dir, canonical_name);
    let safe_name = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let mut final_long = make_long_path(&final_path);

    if let Ok(existing_meta) = fs::symlink_metadata(&final_path) {
        let mut same_content = false;
        if !existing_meta.file_type().is_symlink()
            && existing_meta.file_type().is_file()
            && let Ok(incoming_meta) = fs::metadata(extracted)
            && existing_meta.len() == incoming_meta.len()
            && let (Ok(existing_hash), Ok(incoming_hash)) = (
                hash_file(&final_path, true, false, false),
                hash_file(extracted, true, false, false),
            )
        {
            same_content = existing_hash.sha1 == incoming_hash.sha1;
        }

        if same_content {
            let _ = fs::remove_file(extracted);
            return Ok(PlaceResult {
                status: PlaceStatus::AlreadyPresent,
                final_path,
                reason: None,
            });
        }

        let mut stem = final_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("_")
            .to_string();
        let ext = final_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let mut region = String::new();
        if let Some(m) = REGION_SUFFIX_RE.find(&stem) {
            region = m.as_str().to_string();
            stem.truncate(m.start());
        }

        let mut suffix_num: u64 = 2;
        loop {
            let candidate_name = format!("{stem} ({suffix_num}){region}{ext}");
            let candidate = safe_target_path(target_dir, &candidate_name);
            if fs::symlink_metadata(&candidate).is_err() {
                final_path = candidate;
                final_long = make_long_path(&final_path);
                break;
            }
            suffix_num += 1;
        }
        tracing::warn!(
            existing = %safe_name,
            chosen = %final_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
            "collision with different hash; using alternate filename"
        );
    }

    move_file(extracted, &final_long)?;
    Ok(PlaceResult {
        status: PlaceStatus::Placed,
        final_path,
        reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn place_file_sanitizes_dedups_and_handles_collisions() {
        let tmp = TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");

        let inc1 = tmp.path().join("inc1.bin");
        fs::write(&inc1, b"payload-a").unwrap();
        let r1 = place_file(&inc1, &out_dir, "AUX: Game? (USA).bin").unwrap();
        assert_eq!(r1.status, PlaceStatus::Placed);
        assert_eq!(r1.final_path.file_name().unwrap(), "AUX - Game- (USA).bin");

        // Same content -> already_present and incoming removed.
        let inc2 = tmp.path().join("inc2.bin");
        fs::write(&inc2, b"payload-a").unwrap();
        let r2 = place_file(&inc2, &out_dir, "AUX: Game? (USA).bin").unwrap();
        assert_eq!(r2.status, PlaceStatus::AlreadyPresent);
        assert_eq!(r2.final_path, r1.final_path);
        assert!(!inc2.exists());

        // Different content -> suffixed preserving region tag.
        let inc3 = tmp.path().join("inc3.bin");
        fs::write(&inc3, b"payload-b").unwrap();
        let r3 = place_file(&inc3, &out_dir, "AUX: Game? (USA).bin").unwrap();
        assert_eq!(r3.status, PlaceStatus::Placed);
        assert_eq!(
            r3.final_path.file_name().unwrap(),
            "AUX - Game- (2) (USA).bin"
        );
        assert_eq!(fs::read(&r3.final_path).unwrap(), b"payload-b");
    }
}
