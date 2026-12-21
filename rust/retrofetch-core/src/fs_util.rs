//! Filesystem helpers for atomic writes, path containment, and sidecar file locking.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

/// Normalize CRLF and lone CR line endings to LF.
fn normalize_lf(content: &str) -> String {
    if !content.contains('\r') {
        return content.to_owned();
    }
    content.replace("\r\n", "\n").replace('\r', "\n")
}

/// Atomically write raw bytes to `path` via a unique sibling temp file and rename.
pub fn atomic_write_bytes(path: &Path, content: &[u8], fsync: bool) -> io::Result<()> {
    let _ = atomic_write_bytes_with_metadata(path, content, fsync)?;
    Ok(())
}

/// Atomically write raw bytes to `path` and return the resulting file metadata.
pub fn atomic_write_bytes_with_metadata(
    path: &Path,
    content: &[u8],
    fsync: bool,
) -> io::Result<Metadata> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let prefix = format!(".{fname}.");

    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".tmp")
        .tempfile_in(parent)?;

    tmp.write_all(content)?;
    tmp.flush()?;
    if fsync {
        tmp.as_file().sync_all()?;
    }
    let meta = tmp.as_file().metadata()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(meta)
}

/// Atomically write UTF-8 text (LF-normalized) to `path`.
pub fn atomic_write_text(path: &Path, content: &str, fsync: bool) -> io::Result<()> {
    let normalized = normalize_lf(content);
    atomic_write_bytes(path, normalized.as_bytes(), fsync)
}

/// Atomically write UTF-8 text (LF-normalized) to `path` and return its metadata.
pub fn atomic_write_text_with_metadata(
    path: &Path,
    content: &str,
    fsync: bool,
) -> io::Result<Metadata> {
    let normalized = normalize_lf(content);
    atomic_write_bytes_with_metadata(path, normalized.as_bytes(), fsync)
}

/// Resolve `target` and verify it is strictly contained within `base`.
///
/// Works whether `target` already exists on disk or not. Existing ancestors are
/// canonicalized so symlinks cannot escape `base`, and non-existent tail
/// components are lexically normalized while rejecting traversal outside `base`.
pub fn ensure_contained(base: &Path, target: &Path) -> io::Result<PathBuf> {
    let canon_base = fs::canonicalize(base)?;
    let candidate = if target.is_absolute() {
        target.to_path_buf()
    } else {
        canon_base.join(target)
    };

    let resolved = if candidate.exists() {
        fs::canonicalize(&candidate)?
    } else {
        // Walk up to the deepest existing ancestor, canonicalize it, then
        // lexically apply the remaining components.
        let mut ancestor = candidate.as_path();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !ancestor.exists() {
            let Some(name) = ancestor.file_name() else {
                break;
            };
            tail.push(name.to_os_string());
            let Some(parent) = ancestor.parent() else {
                break;
            };
            ancestor = parent;
        }
        let mut built = fs::canonicalize(ancestor)?;
        for comp in tail.into_iter().rev() {
            for part in Path::new(&comp).components() {
                match part {
                    Component::Normal(seg) => built.push(seg),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        if !built.pop() {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!("path escapes base directory: {}", target.display()),
                            ));
                        }
                    }
                    Component::RootDir | Component::Prefix(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("unexpected root/prefix component: {}", target.display()),
                        ));
                    }
                }
            }
        }
        built
    };

    if !resolved.starts_with(&canon_base) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "path {} escapes base directory {}",
                resolved.display(),
                canon_base.display()
            ),
        ));
    }
    Ok(resolved)
}

/// Return `true` iff `path` exists, is a regular file, and is not a symlink.
pub fn is_regular_non_symlink(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_file(),
        Err(_) => false,
    }
}

/// RAII guard holding an exclusive OS lock on a sidecar `.lock` file.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquire an exclusive OS lock on a dedicated sidecar `.lock` file for `path`.
///
/// Locking a sidecar rather than `path` itself ensures atomic renames onto
/// `path` never invalidate or conflict with the held lock.
pub fn lock_sidecar(path: &Path) -> io::Result<FileLock> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("retrofetch");
    let lock_path = parent.join(format!(".{fname}.lock"));

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock()?;
    Ok(FileLock { file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn atomic_write_text_normalizes_crlf_and_replaces() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("sub").join("note.txt");
        atomic_write_text(&target, "line1\r\nline2\rline3\n", false).unwrap();
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "line1\nline2\nline3\n"
        );

        atomic_write_text(&target, "updated\n", true).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "updated\n");
    }

    #[test]
    fn ensure_contained_allows_inside_and_rejects_escape() {
        let dir = TempDir::new().unwrap();
        let inside = dir.path().join("a/b/file.zip");
        let resolved = ensure_contained(dir.path(), &inside).unwrap();
        assert!(resolved.ends_with("a/b/file.zip"));

        let escape = dir.path().join("..").join("outside.txt");
        let err = ensure_contained(dir.path(), &escape).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn is_regular_non_symlink_rejects_dir_missing_and_symlink() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("rom.nes");
        fs::write(&file_path, b"NES").unwrap();

        assert!(is_regular_non_symlink(&file_path));
        assert!(!is_regular_non_symlink(dir.path()));
        assert!(!is_regular_non_symlink(&dir.path().join("missing.nes")));

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.nes");
            std::os::unix::fs::symlink(&file_path, &link_path).unwrap();
            assert!(!is_regular_non_symlink(&link_path));
        }
    }

    #[test]
    fn lock_sidecar_creates_lock_and_releases_on_drop() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("cache.json");
        {
            let _guard = lock_sidecar(&target).unwrap();
            assert!(dir.path().join(".cache.json.lock").exists());
        }
        // Re-acquiring after drop succeeds immediately.
        let _guard2 = lock_sidecar(&target).unwrap();
    }
}
