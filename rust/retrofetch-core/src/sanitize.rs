//! Filename sanitization and Windows long-path utilities.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

/// Maximum Windows path length budget before truncation or `\\?\` prefixing.
pub const MAX_WINDOWS_PATH: usize = 240;

/// Trailing region tag regex, e.g. `" (USA)"` or `" (Japan, USA)"`.
pub static REGION_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\s+\([^)]+\))$").expect("valid REGION_SUFFIX_RE"));

static FORBIDDEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\x00-\x1f<>:"/\\|?*]"#).expect("valid FORBIDDEN_RE"));
static COLON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*:\s*").expect("valid COLON_RE"));
static MULTI_DASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-{2,}").expect("valid MULTI_DASH_RE"));
static MULTI_SPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("valid MULTI_SPACE_RE"));
static EXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9]{1,10}$").expect("valid EXT_RE"));

fn is_reserved_windows_name(upper: &str) -> bool {
    if matches!(upper, "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if let Some(rest) = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
    {
        return rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9');
    }
    false
}

/// Length (in characters) of the absolute directory prefix including trailing separator.
pub fn dir_prefix_length(target_dir: &Path) -> usize {
    let abs = std::path::absolute(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    let s = abs.to_string_lossy();
    let char_len = s.chars().count();
    if s.ends_with(std::path::MAIN_SEPARATOR) {
        char_len
    } else {
        char_len + 1
    }
}

fn split_extension(name: &str) -> (&str, &str) {
    let Some(dot_idx) = name.rfind('.') else {
        return (name, "");
    };
    let ext_raw = &name[dot_idx + 1..];
    if ext_raw.is_empty() || !EXT_RE.is_match(ext_raw) {
        return (name, "");
    }
    (&name[..dot_idx], &name[dot_idx..])
}

fn truncate_with_region(
    title: &str,
    region: &str,
    ext: &str,
    limit: usize,
    fallback: &str,
) -> String {
    let overhead = region.chars().count() + ext.chars().count();
    let max_title = limit.saturating_sub(overhead).max(1);
    let truncated_raw: String = title.chars().take(max_title).collect();
    let truncated = truncated_raw.trim_end_matches(['.', ' ']);
    let final_title = if truncated.is_empty() {
        fallback
    } else {
        truncated
    };
    format!("{final_title}{region}{ext}")
}

fn sanitize_inner(name: &str, dest_dir: Option<&Path>, fallback: &str) -> String {
    let fb = if fallback.is_empty() { "_" } else { fallback };
    if name.is_empty() {
        return fb.to_owned();
    }
    let trimmed = name.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return fb.to_owned();
    }

    let (stem, ext) = split_extension(trimmed);
    let cleaned = COLON_RE.replace_all(stem, " - ");
    let cleaned = FORBIDDEN_RE.replace_all(&cleaned, "-");
    let cleaned = MULTI_DASH_RE.replace_all(&cleaned, "-");
    let cleaned = MULTI_SPACE_RE.replace_all(&cleaned, " ");
    let mut cleaned = cleaned.trim_end_matches(['.', ' ']).trim().to_owned();

    let mut region = String::new();
    if let Some(m) = REGION_SUFFIX_RE.find(&cleaned) {
        region = m.as_str().to_owned();
        cleaned = cleaned[..m.start()].trim_end_matches(['.', ' ']).to_owned();
    }

    if cleaned.is_empty() {
        cleaned = fb.to_owned();
    }
    if is_reserved_windows_name(&cleaned.to_ascii_uppercase()) {
        cleaned.push('_');
    }

    let result = format!("{cleaned}{region}{ext}");
    let result_len = result.chars().count();
    let limit = MAX_WINDOWS_PATH;

    match dest_dir {
        None => {
            if result_len > limit {
                truncate_with_region(&cleaned, &region, ext, limit, fb)
            } else {
                result
            }
        }
        Some(dir) => {
            let dir_prefix_len = dir_prefix_length(dir);
            let total = dir_prefix_len + result_len;
            if total > limit {
                let overflow = total - limit;
                let new_limit = result_len.saturating_sub(overflow);
                truncate_with_region(&cleaned, &region, ext, new_limit, fb)
            } else {
                result
            }
        }
    }
}

/// Sanitize a filename for cross-platform safety, using `fallback` when the stem becomes empty.
pub fn sanitize_filename(name: &str, fallback: &str) -> String {
    sanitize_inner(name, None, fallback)
}

/// Sanitize a filename for cross-platform safety, truncating if `dest_dir` + filename exceeds
/// [`MAX_WINDOWS_PATH`].
pub fn sanitize_filename_for_dir(name: &str, dest_dir: Option<&Path>) -> String {
    sanitize_inner(name, dest_dir, "_")
}

/// Convert a Windows path longer than [`MAX_WINDOWS_PATH`] to an extended-length `\\?\` path.
/// No-op on non-Windows platforms.
pub fn make_long_path(path: &Path) -> PathBuf {
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if s.starts_with(r"\\?\") || s.chars().count() <= MAX_WINDOWS_PATH {
            return path.to_path_buf();
        }
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let abs_s = abs.to_string_lossy();
        if let Some(unc) = abs_s.strip_prefix(r"\\") {
            PathBuf::from(format!(r"\\?\UNC\{unc}"))
        } else {
            PathBuf::from(format!(r"\\?\{abs_s}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_colons_and_forbidden_chars() {
        assert_eq!(
            sanitize_filename("Legend of Zelda: Ocarina of Time (USA).z64", "_"),
            "Legend of Zelda - Ocarina of Time (USA).z64"
        );
        assert_eq!(
            sanitize_filename("Game<Name>*|?.zip", "_"),
            "Game-Name-.zip"
        );
    }

    #[test]
    fn escapes_windows_reserved_device_names() {
        assert_eq!(sanitize_filename("CON.zip", "_"), "CON_.zip");
        assert_eq!(sanitize_filename("nul (USA).nes", "_"), "nul_ (USA).nes");
        assert_eq!(sanitize_filename("COM1.rom", "_"), "COM1_.rom");
        assert_eq!(sanitize_filename("LPT9", "_"), "LPT9_");
        assert_eq!(sanitize_filename("COM0.rom", "_"), "COM0.rom");
    }

    #[test]
    fn empty_or_dots_only_uses_fallback() {
        assert_eq!(sanitize_filename("", "_"), "_");
        assert_eq!(sanitize_filename("...   ", "fallback"), "fallback");
        assert_eq!(sanitize_filename("....zip", "untitled"), "untitled.zip");
        assert_eq!(sanitize_filename(" (USA).zip", "untitled"), "(USA).zip");
    }

    #[test]
    fn truncates_long_names_preserving_region_and_extension() {
        let long_title = "A".repeat(260);
        let input = format!("{long_title} (USA).zip");
        let out = sanitize_filename(&input, "_");
        assert!(out.chars().count() <= MAX_WINDOWS_PATH);
        assert!(out.ends_with(" (USA).zip"));
    }

    #[test]
    fn truncates_with_dest_dir_budget() {
        let long_dir = PathBuf::from(format!("/{}", "d".repeat(200)));
        let input = format!("{} (USA).zip", "B".repeat(80));
        let out = sanitize_filename_for_dir(&input, Some(&long_dir));
        assert!(out.ends_with(" (USA).zip"));
        assert!(dir_prefix_length(&long_dir) + out.chars().count() <= MAX_WINDOWS_PATH);
    }
}
