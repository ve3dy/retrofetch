//! Bundled static resources with runtime executable/repository override lookup.

use std::io;
use std::path::{Path, PathBuf};

/// Embedded default `consoles.yml`.
pub const BUNDLED_CONSOLES_YML: &str = include_str!("../../../consoles.yml");
/// Embedded `config.yml.example`.
pub const BUNDLED_CONFIG_EXAMPLE: &str = include_str!("../../../config.yml.example");
/// Embedded `overrides.yml.example`.
pub const BUNDLED_OVERRIDES_EXAMPLE: &str = include_str!("../../../overrides.yml.example");
/// Embedded `.env.example`.
pub const BUNDLED_ENV_EXAMPLE: &str = include_str!("../../../.env.example");
/// Embedded No-Intro NES DAT file.
pub const BUNDLED_NES_DAT: &[u8] = include_bytes!("../../../dats/no-intro/nes.dat");
/// Embedded No-Intro Virtual Boy DAT file.
pub const BUNDLED_VIRTUALBOY_DAT: &[u8] = include_bytes!("../../../dats/no-intro/virtualboy.dat");

/// Return bundled UTF-8 text for a known top-level resource filename, if embedded.
pub fn read_bundled_text(name: &str) -> Option<&'static str> {
    match name {
        "consoles.yml" => Some(BUNDLED_CONSOLES_YML),
        "config.yml.example" => Some(BUNDLED_CONFIG_EXAMPLE),
        "overrides.yml.example" => Some(BUNDLED_OVERRIDES_EXAMPLE),
        ".env.example" => Some(BUNDLED_ENV_EXAMPLE),
        _ => None,
    }
}

/// Return bundled DAT file bytes for `(subdir, filename)`, if embedded.
pub fn embedded_dat_bytes(subdir: &str, filename: &str) -> Option<&'static [u8]> {
    match (subdir, filename) {
        ("no-intro", "nes.dat") => Some(BUNDLED_NES_DAT),
        ("no-intro", "virtualboy.dat") => Some(BUNDLED_VIRTUALBOY_DAT),
        _ => None,
    }
}

/// Locate a bundled data file or directory on disk by name.
///
/// Search order (does NOT check CWD; callers use `config::resolve_data_path` for CWD override):
/// 1. Sibling of the running executable (`<exe_dir>/<name>`).
/// 2. Parent of the executable directory (`<exe_dir>/../<name>`).
/// 3. Repository root derived from `CARGO_MANIFEST_DIR` during development/testing.
pub fn find_data_file(name: &str) -> io::Result<PathBuf> {
    let mut tried: Vec<PathBuf> = Vec::new();

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let sibling = exe_dir.join(name);
        if sibling.exists() {
            return Ok(sibling);
        }
        tried.push(sibling);

        if let Some(parent) = exe_dir.parent() {
            let parent_candidate = parent.join(name);
            if parent_candidate.exists() {
                return Ok(parent_candidate);
            }
            tried.push(parent_candidate);
        }
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(repo_root) = manifest_dir.parent().and_then(Path::parent) {
        let repo_candidate = repo_root.join(name);
        if repo_candidate.exists() {
            return Ok(repo_candidate);
        }
        tried.push(repo_candidate);
    }

    let tried_list = tried
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("Could not locate bundled data {name:?}. Tried: {tried_list}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_texts_and_dats_are_embedded() {
        assert!(
            read_bundled_text("consoles.yml")
                .unwrap()
                .contains("consoles:")
        );
        assert!(
            read_bundled_text("config.yml.example")
                .unwrap()
                .contains("roms_root:")
        );
        assert!(
            read_bundled_text("overrides.yml.example")
                .unwrap()
                .contains("consoles:")
        );
        assert!(read_bundled_text(".env.example").is_some());
        assert!(read_bundled_text("nonexistent.yml").is_none());

        assert!(
            !embedded_dat_bytes("no-intro", "nes.dat")
                .unwrap()
                .is_empty()
        );
        assert!(
            !embedded_dat_bytes("no-intro", "virtualboy.dat")
                .unwrap()
                .is_empty()
        );
        assert!(embedded_dat_bytes("no-intro", "missing.dat").is_none());
    }

    #[test]
    fn find_data_file_locates_repo_consoles_and_dats() {
        let consoles = find_data_file("consoles.yml").unwrap();
        assert!(consoles.is_file());
        let dats = find_data_file("dats").unwrap();
        assert!(dats.is_dir());
        assert!(find_data_file("definitely_missing_file_xyz").is_err());
    }
}
