//! Read-only local-library readiness checks; no extraction or device access.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::catalog::parse_nointro_name;

const EXCLUDED_NAMES: &[&str] = &[
    ".retrofetch-state.json",
    ".retrofetch-staging",
    ".multidisc-staging",
    ".addons",
    ".git",
    "__pycache__",
    "info.json",
    "manifest.install",
    "systeminfo.txt",
    "gamelist.xml",
];

const ARCHIVE_EXTS: &[&str] = &[".zip", ".7z", ".rar", ".tar", ".gz", ".xz"];
const LAUNCH_EXTS: &[&str] = &[
    ".m3u", ".cue", ".chd", ".iso", ".rvz", ".gcz", ".cso", ".pbp", ".nro",
];
const PARTIAL_EXTS: &[&str] = &[".part", ".partial", ".crdownload"];

static CUE_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^FILE(?:\s|$)").expect("valid regex"));
static CUE_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^FILE\s+(?:"([^"\r\n]+)"|([^"\s]+))\s+\S+\s*$"#).expect("valid regex")
});
static URI_SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").expect("valid regex"));

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("{0}")]
    UnsafeLibrary(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditIssue {
    pub severity: String,
    pub code: String,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub root: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub error_count: usize,
    pub warning_count: usize,
    pub issues: Vec<AuditIssue>,
}

impl AuditReport {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_string_lossy().into_owned(),
            file_count: 0,
            total_bytes: 0,
            error_count: 0,
            warning_count: 0,
            issues: Vec::new(),
        }
    }

    fn push_issue(&mut self, root: &Path, severity: &str, code: &str, path: &Path, detail: String) {
        let display_path = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        self.issues.push(AuditIssue {
            severity: severity.to_string(),
            code: code.to_string(),
            path: display_path,
            detail,
        });
        match severity {
            "error" => self.error_count += 1,
            "warning" => self.warning_count += 1,
            _ => {}
        }
    }
}

fn unsafe_name(name: &str) -> bool {
    name.contains('\\') || name.chars().any(|c| c.is_control())
}

fn lower_suffix(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default()
}

fn is_excluded(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    if EXCLUDED_NAMES.contains(&name.as_str()) || name.starts_with(".retrofetch-") {
        return true;
    }
    let suffix = lower_suffix(path);
    matches!(suffix.as_str(), ".url" | ".desktop")
}

fn make_absolute_lexical(path: &Path) -> Result<PathBuf, AuditError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| AuditError::UnsafeLibrary(format!("Cannot read library: {e}")))?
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

/// Return sorted absolute files, excluding housekeeping; fail closed on unsafe paths.
///
/// Excluded directories are not traversed. Included hidden directories are ordinary
/// library content. Symlinks are rejected even when their own name is excluded.
pub fn collect_library_files(root: &Path) -> Result<Vec<PathBuf>, AuditError> {
    let abs_root = make_absolute_lexical(root)?;

    // Check every ancestor from root down to `abs_root` for symlinks.
    let mut ancestors: Vec<&Path> = abs_root.ancestors().collect();
    ancestors.reverse();
    for ancestor in ancestors {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        let meta = fs::symlink_metadata(ancestor)
            .map_err(|e| AuditError::UnsafeLibrary(format!("Cannot read library: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(AuditError::UnsafeLibrary(format!(
                "Symlink is not allowed: {}",
                ancestor.display()
            )));
        }
    }

    let root_meta = fs::metadata(&abs_root).map_err(|_| {
        AuditError::UnsafeLibrary(format!(
            "Library root is not a directory: {}",
            abs_root.display()
        ))
    })?;
    if !root_meta.is_dir() {
        return Err(AuditError::UnsafeLibrary(format!(
            "Library root is not a directory: {}",
            abs_root.display()
        )));
    }

    let resolved_root = fs::canonicalize(&abs_root)
        .map_err(|e| AuditError::UnsafeLibrary(format!("Cannot read library: {e}")))?;

    let mut files: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<PathBuf> = vec![resolved_root];

    while let Some(directory) = pending.pop() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&directory)
            .map_err(|e| AuditError::UnsafeLibrary(format!("Cannot read library: {e}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| AuditError::UnsafeLibrary(format!("Cannot read library: {e}")))?
            .into_iter()
            .map(|e| e.path())
            .collect();
        entries.sort();

        let mut names: HashMap<String, String> = HashMap::new();
        for path in entries {
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| AuditError::UnsafeLibrary(format!("Cannot read library: {e}")))?;
            let ft = meta.file_type();
            if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
                return Err(AuditError::UnsafeLibrary(format!(
                    "Not a regular file or directory (symlinks forbidden): {}",
                    path.display()
                )));
            }
            if is_excluded(&path) {
                continue;
            }
            let file_name = path.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
                AuditError::UnsafeLibrary(format!("Unsafe Android SD filename: {}", path.display()))
            })?;
            if unsafe_name(file_name) {
                return Err(AuditError::UnsafeLibrary(format!(
                    "Unsafe Android SD filename: {}",
                    path.display()
                )));
            }
            let folded = file_name.to_lowercase();
            if let Some(existing) = names.get(&folded) {
                return Err(AuditError::UnsafeLibrary(format!(
                    "Casefold collision in {}: {} / {}",
                    directory.display(),
                    existing,
                    file_name
                )));
            }
            names.insert(folded, file_name.to_string());

            if ft.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }

    files.sort();
    Ok(files)
}

enum RefError {
    Missing(String),
    Unsafe(String),
}

fn has_windows_drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn exists_exact_case(parent: &Path, expected_name: &str) -> bool {
    let Ok(entries) = fs::read_dir(parent) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.file_name().to_str() == Some(expected_name))
}

fn resolve_reference(
    root: &Path,
    playlist: &Path,
    text: &str,
    files: &HashSet<PathBuf>,
) -> Result<PathBuf, RefError> {
    if text.is_empty()
        || unsafe_name(text)
        || Path::new(text).is_absolute()
        || has_windows_drive(text)
        || URI_SCHEME_RE.is_match(text)
    {
        return Err(RefError::Unsafe(
            "Reference must be a safe relative file path".to_string(),
        ));
    }

    let mut target = playlist.parent().unwrap_or(root).to_path_buf();
    let parts: Vec<&str> = text.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err(RefError::Unsafe(
            "Reference must be a safe relative file path".to_string(),
        ));
    }

    for (index, part) in parts.iter().enumerate() {
        let prev_dir = target.clone();
        target.push(part);
        if let Ok(meta) = fs::symlink_metadata(&target)
            && meta.file_type().is_symlink()
        {
            return Err(RefError::Unsafe(
                "Reference traverses a symlink".to_string(),
            ));
        }
        if index < parts.len() - 1 {
            if !target.is_dir() {
                return Err(RefError::Missing(format!(
                    "Missing reference directory: {}",
                    target.display()
                )));
            }
            if *part != "." && *part != ".." && !exists_exact_case(&prev_dir, part) {
                return Err(RefError::Missing(format!(
                    "Missing reference directory: {}",
                    target.display()
                )));
            }
        }
        target = normalize_lexical(&target);
        if !target.starts_with(root) {
            return Err(RefError::Unsafe(
                "Reference escapes the library root".to_string(),
            ));
        }
    }

    let final_name = target.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let final_parent = target.parent().unwrap_or(root);
    if !target.is_file() || !exists_exact_case(final_parent, final_name) {
        return Err(RefError::Missing(format!(
            "Missing regular file (paths are case-sensitive): {text}"
        )));
    }
    if !files.contains(&target) {
        return Err(RefError::Unsafe(
            "Reference points to excluded library content".to_string(),
        ));
    }
    Ok(target)
}

/// Return JSON-safe readiness issues, never changing library content.
pub fn audit_library(root: &Path) -> AuditReport {
    let abs_root = make_absolute_lexical(root).unwrap_or_else(|_| root.to_path_buf());
    let mut report = AuditReport::new(&abs_root);

    let files = match collect_library_files(&abs_root) {
        Ok(f) => f,
        Err(err) => {
            report.push_issue(
                &abs_root,
                "error",
                "unsafe_library",
                &abs_root,
                err.to_string(),
            );
            return report;
        }
    };

    let resolved_root = fs::canonicalize(&abs_root).unwrap_or(abs_root);
    report.root = resolved_root.to_string_lossy().into_owned();
    report.file_count = files.len();

    let file_set: HashSet<PathBuf> = files.iter().cloned().collect();
    let mut referenced: HashSet<PathBuf> = HashSet::new();
    let mut dependencies: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();

    for path in &files {
        let suffix = lower_suffix(path);
        let size = match fs::metadata(path) {
            Ok(meta) => meta.len(),
            Err(err) => {
                let code = if matches!(suffix.as_str(), ".m3u" | ".cue") {
                    "unreadable_playlist"
                } else {
                    "unreadable_file"
                };
                report.push_issue(&resolved_root, "error", code, path, err.to_string());
                continue;
            }
        };
        report.total_bytes = report.total_bytes.saturating_add(size);

        if size == 0 {
            report.push_issue(
                &resolved_root,
                "error",
                "empty_file",
                path,
                "File has zero bytes".to_string(),
            );
        }
        if PARTIAL_EXTS.contains(&suffix.as_str()) {
            report.push_issue(
                &resolved_root,
                "error",
                "partial_download",
                path,
                "Incomplete download requires attention".to_string(),
            );
        }
        if ARCHIVE_EXTS.contains(&suffix.as_str()) {
            report.push_issue(
                &resolved_root,
                "warning",
                "source_archive",
                path,
                "Archive may need preparation for the selected emulator; not evidence of corruption"
                    .to_string(),
            );
        }
        if suffix == ".nro"
            && let Ok(rel) = path.strip_prefix(&resolved_root)
            && rel.components().count() > 2
        {
            report.push_issue(
                &resolved_root,
                "warning",
                "nested_nro",
                path,
                "Nested NRO may introduce an extra ES-DE folder; review launch layout".to_string(),
            );
        }

        if !matches!(suffix.as_str(), ".m3u" | ".cue") {
            continue;
        }

        let raw_text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(err) => {
                report.push_issue(
                    &resolved_root,
                    "error",
                    "unreadable_playlist",
                    path,
                    err.to_string(),
                );
                continue;
            }
        };
        let text = raw_text.strip_prefix('\u{feff}').unwrap_or(&raw_text);

        let mut references: Vec<(usize, String)> = Vec::new();
        for (idx, raw_line) in text.lines().enumerate() {
            let number = idx + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if suffix == ".cue" {
                if !CUE_PREFIX_RE.is_match(line) {
                    continue;
                }
                let Some(caps) = CUE_FILE_RE.captures(line) else {
                    report.push_issue(
                        &resolved_root,
                        "error",
                        "malformed_playlist",
                        path,
                        format!("Malformed CUE FILE record on line {number}"),
                    );
                    continue;
                };
                let target_ref = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .map(|m| m.as_str())
                    .unwrap_or("");
                references.push((number, target_ref.to_string()));
            } else {
                references.push((number, line.to_string()));
            }
        }

        if references.is_empty() {
            report.push_issue(
                &resolved_root,
                "error",
                "malformed_playlist",
                path,
                "Playlist contains no file references".to_string(),
            );
        }

        for (number, reference) in references {
            match resolve_reference(&resolved_root, path, &reference, &file_set) {
                Ok(target) => {
                    referenced.insert(target.clone());
                    let target_suffix = lower_suffix(&target);
                    if matches!(target_suffix.as_str(), ".m3u" | ".cue") {
                        dependencies.entry(path.clone()).or_default().push(target);
                    }
                }
                Err(RefError::Missing(detail)) => {
                    report.push_issue(
                        &resolved_root,
                        "error",
                        "missing_reference",
                        path,
                        format!("Line {number}: {detail}"),
                    );
                }
                Err(RefError::Unsafe(detail)) => {
                    report.push_issue(
                        &resolved_root,
                        "error",
                        "unsafe_reference",
                        path,
                        format!("Line {number}: {detail}: {reference}"),
                    );
                }
            }
        }
    }

    // Iterative DFS handles long chains without recursion limits.
    let mut active: HashSet<PathBuf> = HashSet::new();
    let mut finished: HashSet<PathBuf> = HashSet::new();
    for start in dependencies.keys() {
        let mut stack: Vec<(PathBuf, bool)> = vec![(start.clone(), false)];
        while let Some((node, leaving)) = stack.pop() {
            if leaving {
                active.remove(&node);
                finished.insert(node);
            } else if active.contains(&node) {
                report.push_issue(
                    &resolved_root,
                    "error",
                    "cyclic_playlist",
                    &node,
                    "Playlist dependency cycle; review references".to_string(),
                );
            } else if !finished.contains(&node) {
                active.insert(node.clone());
                stack.push((node.clone(), true));
                if let Some(children) = dependencies.get(&node) {
                    for child in children.iter().rev() {
                        stack.push((child.clone(), false));
                    }
                }
            }
        }
    }

    // Filename candidates only; byte identity requires a separate hash audit.
    type GroupKey = (String, String, Vec<String>, Option<String>, Vec<String>);
    let mut groups: BTreeMap<GroupKey, Vec<(PathBuf, Option<u32>)>> = BTreeMap::new();
    for path in &files {
        let Ok(relative) = path.strip_prefix(&resolved_root) else {
            continue;
        };
        let suffix = lower_suffix(path);
        let has_hidden_part = relative
            .components()
            .any(|c| c.as_os_str().to_str().is_some_and(|s| s.starts_with('.')));
        if referenced.contains(path) || !LAUNCH_EXTS.contains(&suffix.as_str()) || has_hidden_part {
            continue;
        }
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let parsed = parse_nointro_name(file_name);
        let rel_parts: Vec<&str> = relative
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();
        let system = if rel_parts.len() > 1 {
            rel_parts[0].to_string()
        } else {
            String::new()
        };
        let mut regions = parsed.regions;
        regions.sort();
        let mut tags = parsed.tags;
        tags.sort();
        let key: GroupKey = (
            system,
            parsed.title.to_lowercase(),
            regions,
            parsed.revision,
            tags,
        );
        groups
            .entry(key)
            .or_default()
            .push((path.clone(), parsed.disc));
    }

    for entries in groups.values() {
        let discs: HashSet<u32> = entries.iter().filter_map(|(_, d)| *d).collect();
        if discs.len() > 1 {
            let joined = entries
                .iter()
                .map(|(p, _)| {
                    p.strip_prefix(&resolved_root)
                        .unwrap_or(p)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
                .join(", ");
            report.push_issue(
                &resolved_root,
                "warning",
                "multidisc_review",
                &entries[0].0,
                format!(
                    "Separate disc launch candidates; review ES-DE visibility/emulator handling (not duplicate bytes): {joined}"
                ),
            );
        }

        let mut by_disc: BTreeMap<Option<u32>, Vec<&PathBuf>> = BTreeMap::new();
        for (path, disc) in entries {
            by_disc.entry(*disc).or_default().push(path);
        }
        for candidates in by_disc.values() {
            if candidates.len() > 1 {
                let joined = candidates
                    .iter()
                    .map(|p| {
                        p.strip_prefix(&resolved_root)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                report.push_issue(
                    &resolved_root,
                    "warning",
                    "duplicate_candidate",
                    candidates[0],
                    format!(
                        "Same-release launch candidates, not proven duplicate bytes; review: {joined}"
                    ),
                );
            }
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn put(root: &Path, rel: &str, content: &str) -> PathBuf {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn clean_library_and_housekeeping_excluded() {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        put(
            &root,
            "psx/Game.m3u/Game.m3u",
            "\u{feff}# comment\n../.hidden/disc.cue\n",
        );
        put(
            &root,
            "psx/.hidden/disc.cue",
            "FILE \"../.discs/Track 1.bin\" BINARY\nTRACK 01 MODE2/2352\n",
        );
        put(&root, "psx/.discs/Track 1.bin", "fixture");
        put(&root, ".retrofetch-state.json", "{}");
        put(&root, "psx/info.json", "{}");

        let report = audit_library(&root);
        assert_eq!(report.error_count, 0);
        assert_eq!(report.warning_count, 0);
        assert_eq!(report.file_count, 3);
        assert!(report.issues.is_empty());

        let json = serde_json::to_value(&report).unwrap();
        for key in [
            "root",
            "file_count",
            "total_bytes",
            "error_count",
            "warning_count",
            "issues",
        ] {
            assert!(json.get(key).is_some(), "missing JSON key {key}");
        }
    }

    #[test]
    fn missing_cue_reference_and_archive_warning() {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        put(&root, "psx/game.cue", "FILE \"missing.bin\" BINARY\n");
        put(&root, "snes/source.zip", "zipdata");
        put(&root, "snes/empty.sfc", "");

        let report = audit_library(&root);
        assert_eq!(report.error_count, 2);
        assert_eq!(report.warning_count, 1);
        let codes: HashSet<&str> = report.issues.iter().map(|i| i.code.as_str()).collect();
        assert!(codes.contains("missing_reference"));
        assert!(codes.contains("source_archive"));
        assert!(codes.contains("empty_file"));
    }

    #[test]
    fn rejects_unsafe_names_and_symlinks() {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        put(&root, "bad\x01.chd", "x");
        assert!(collect_library_files(&root).is_err());
        let report = audit_library(&root);
        assert_eq!(report.error_count, 1);
        assert_eq!(report.issues[0].code, "unsafe_library");

        #[cfg(unix)]
        {
            let tmp2 = TempDir::new().unwrap();
            let root2 = fs::canonicalize(tmp2.path()).unwrap();
            let real = put(&root2, "game.chd", "data");
            std::os::unix::fs::symlink(&real, root2.join("link.chd")).unwrap();
            assert!(collect_library_files(&root2).is_err());
        }
    }
}
