//! DAT acquisition and bundled snapshot lookup.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::{ConsolesFile, is_supported_class};
use crate::resources::{embedded_dat_bytes, find_data_file};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatLocation {
    File(PathBuf),
    Embedded {
        subdir: String,
        filename: String,
        bytes: &'static [u8],
    },
}

/// Resolve the console's DAT `(subdir, primary_stem, dat_system_stem)` following `region_alias_of` chains.
fn resolve_dat_candidates<'a>(
    shortname: &'a str,
    consoles: &'a ConsolesFile,
) -> Option<(&'static str, &'a str, Option<&'a str>)> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut current = shortname;

    while seen.insert(current) {
        let entry = consoles.consoles.iter().find(|c| c.shortname == current)?;
        if !is_supported_class(&entry.class) {
            return None;
        }
        let has_dat_system = entry.dat_system.as_deref().is_some_and(|s| !s.is_empty());
        if let Some(parent) = entry.region_alias_of.as_deref().filter(|s| !s.is_empty())
            && !has_dat_system
        {
            current = parent;
            continue;
        }
        let subdir = if entry.cd_based { "redump" } else { "no-intro" };
        let dat_system = entry.dat_system.as_deref().filter(|s| !s.is_empty());
        return Some((subdir, current, dat_system));
    }
    None
}

/// Find a DAT file on disk for `shortname`, following alias chains and checking
/// `<dats_dir>/<subdir>/<shortname>.dat` then `<dats_dir>/<subdir>/<dat_system>.dat`.
pub fn find_dat_for_console(
    shortname: &str,
    consoles: &ConsolesFile,
    dats_dir: Option<&Path>,
) -> Option<PathBuf> {
    let resolved_dir: PathBuf = match dats_dir {
        Some(dir) => dir.to_path_buf(),
        None => find_data_file("dats").ok()?,
    };
    let (subdir, current, dat_system) = resolve_dat_candidates(shortname, consoles)?;

    let candidate = resolved_dir.join(subdir).join(format!("{current}.dat"));
    if candidate.exists() {
        return Some(candidate);
    }
    if let Some(system) = dat_system {
        let alt = resolved_dir.join(subdir).join(format!("{system}.dat"));
        if alt.exists() {
            return Some(alt);
        }
    }
    None
}

/// Find a DAT on disk first, falling back to embedded DAT bytes via `resources::embedded_dat_bytes`.
pub fn find_dat_or_embedded(
    shortname: &str,
    consoles: &ConsolesFile,
    dats_dir: Option<&Path>,
) -> Option<DatLocation> {
    if let Some(path) = find_dat_for_console(shortname, consoles, dats_dir) {
        return Some(DatLocation::File(path));
    }
    let (subdir, current, dat_system) = resolve_dat_candidates(shortname, consoles)?;

    let primary = format!("{current}.dat");
    if let Some(bytes) = embedded_dat_bytes(subdir, &primary) {
        return Some(DatLocation::Embedded {
            subdir: subdir.to_string(),
            filename: primary,
            bytes,
        });
    }
    if let Some(system) = dat_system {
        let alt = format!("{system}.dat");
        if let Some(bytes) = embedded_dat_bytes(subdir, &alt) {
            return Some(DatLocation::Embedded {
                subdir: subdir.to_string(),
                filename: alt,
                bytes,
            });
        }
    }
    None
}

/// Ensure `dats_dir`, `dats_dir/no-intro`, and `dats_dir/redump` exist.
pub fn bootstrap_dats(dats_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dats_dir)?;
    fs::create_dir_all(dats_dir.join("no-intro"))?;
    fs::create_dir_all(dats_dir.join("redump"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConsoleEntry;
    use tempfile::TempDir;

    fn make_entry(
        shortname: &str,
        class: &str,
        cd_based: bool,
        dat_system: Option<&str>,
        region_alias_of: Option<&str>,
    ) -> ConsoleEntry {
        ConsoleEntry {
            shortname: shortname.to_string(),
            display_name: shortname.to_string(),
            class: class.to_string(),
            igdb_platform_id: None,
            dat_system: dat_system.map(str::to_string),
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: Vec::new(),
            cd_based,
            region_alias_of: region_alias_of.map(str::to_string),
            region_filter: None,
            skip_reason: None,
        }
    }

    #[test]
    fn finds_dat_across_alias_chain_and_dat_system() {
        let tmp = TempDir::new().unwrap();
        bootstrap_dats(tmp.path()).unwrap();
        assert!(tmp.path().join("no-intro").is_dir());
        assert!(tmp.path().join("redump").is_dir());

        let snes_dat = tmp
            .path()
            .join("no-intro")
            .join("Nintendo - Super Nintendo Entertainment System.dat");
        fs::write(&snes_dat, "<datafile/>").unwrap();

        let psx_dat = tmp.path().join("redump").join("psx.dat");
        fs::write(&psx_dat, "<datafile/>").unwrap();

        let consoles = ConsolesFile {
            consoles: vec![
                make_entry(
                    "snes",
                    "A",
                    false,
                    Some("Nintendo - Super Nintendo Entertainment System"),
                    None,
                ),
                make_entry("sfc", "A", false, None, Some("snes")),
                make_entry("psx", "B", true, Some("Sony - PlayStation"), None),
                make_entry("amiga", "E", false, None, None),
                make_entry("loop_a", "A", false, None, Some("loop_b")),
                make_entry("loop_b", "A", false, None, Some("loop_a")),
            ],
        };

        assert_eq!(
            find_dat_for_console("sfc", &consoles, Some(tmp.path())),
            Some(snes_dat)
        );
        assert_eq!(
            find_dat_for_console("psx", &consoles, Some(tmp.path())),
            Some(psx_dat)
        );
        assert_eq!(
            find_dat_for_console("amiga", &consoles, Some(tmp.path())),
            None
        );
        assert_eq!(
            find_dat_for_console("loop_a", &consoles, Some(tmp.path())),
            None
        );
    }
}
