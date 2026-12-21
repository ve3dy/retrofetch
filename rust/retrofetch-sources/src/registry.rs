//! Centralized source adapter metadata, discovery, and instantiation.
//!
//! Direct Rust port of `retrofetch/sources/registry.py`.

use std::collections::HashSet;
use std::sync::Arc;

use retrofetch_core::config::{ConsoleEntry, TorrentMode, is_supported_class};

use crate::adapters::archive_org::{
    ArchiveOrgSource, DEFAULT_DOWNLOAD_BASE_URL as ARCHIVE_ORG_DOWNLOAD_BASE_URL,
    DEFAULT_METADATA_BASE_URL as ARCHIVE_ORG_METADATA_BASE_URL,
};
use crate::adapters::coolrom::CoolRomSource;
use crate::adapters::minerva_http::{
    DEFAULT_BASE_URL as MINERVA_BROWSE_BASE_URL, MinervaHttpSource,
};
use crate::adapters::minerva_torrent::{
    DEFAULT_ASSETS_BASE_URL as MINERVA_ASSETS_BASE_URL, MinervaTorrentSource,
};
use crate::adapters::romsfun::RomsfunSource;
use crate::adapters::romsim::RomsimSource;
use crate::adapters::romslab::RomsLabSource;
use crate::adapters::romsretro::RomsretroSource;
use crate::adapters::telegram_switch::{SharedTelegramFeed, TelegramSwitchSource};
use crate::adapters::vimm::VimmSource;
use crate::http::HttpClient;
use crate::types::{SourceAdapter, Transport};

/// Static metadata describing a registered source adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSpec {
    pub name: &'static str,
    pub slug_field: Option<&'static str>,
    pub consoles: &'static [&'static str],
    pub transport: Transport,
    pub is_minerva: bool,
    pub authoritative_minerva: bool,
    pub download_supported: bool,
    pub display_label: &'static str,
    pub cli_label: &'static str,
    pub accepts_enabled: bool,
}

/// Ordered registry of all source adapters, matching Python's `SOURCE_SPECS`.
pub const SOURCE_SPECS: &[SourceSpec] = &[
    SourceSpec {
        name: "minerva_http",
        slug_field: Some("minerva_path"),
        consoles: &[],
        transport: Transport::Http,
        is_minerva: true,
        authoritative_minerva: true,
        download_supported: true,
        display_label: "Minerva",
        cli_label: "minerva",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "minerva_torrent",
        slug_field: Some("minerva_path"),
        consoles: &[],
        transport: Transport::Torrent,
        is_minerva: true,
        authoritative_minerva: true,
        download_supported: true,
        display_label: "Torrent",
        cli_label: "minerva",
        accepts_enabled: true,
    },
    SourceSpec {
        name: "archive_org",
        slug_field: Some("archive_org_identifier"),
        consoles: &[],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: true,
        display_label: "Archive.org",
        cli_label: "archive_org",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "romsfun",
        slug_field: Some("romsfun_slug"),
        consoles: &[],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: true,
        display_label: "RomsFun",
        cli_label: "romsfun",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "romsretro",
        slug_field: Some("romsretro_slug"),
        consoles: &[],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: true,
        display_label: "RomsRetro",
        cli_label: "romsretro",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "coolrom",
        slug_field: Some("coolrom_slug"),
        consoles: &[],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: false,
        display_label: "CoolROM",
        cli_label: "coolrom",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "vimm",
        slug_field: Some("vimm_slug"),
        consoles: &[],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: false,
        display_label: "Vimm",
        cli_label: "vimm",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "romsim",
        slug_field: None,
        consoles: &["switch", "switch2"],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: true,
        display_label: "RomsIM",
        cli_label: "romsim",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "romslab",
        slug_field: None,
        consoles: &["switch", "switch2", "ps5", "xboxseriesx"],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: true,
        display_label: "RomsLab",
        cli_label: "romslab",
        accepts_enabled: false,
    },
    SourceSpec {
        name: "telegram",
        slug_field: None,
        consoles: &["switch"],
        transport: Transport::Http,
        is_minerva: false,
        authoritative_minerva: false,
        download_supported: true,
        display_label: "Telegram",
        cli_label: "telegram",
        accepts_enabled: false,
    },
];

/// Look up a registered [`SourceSpec`] by its canonical source name.
pub fn source_spec(name: &str) -> Option<&'static SourceSpec> {
    SOURCE_SPECS.iter().find(|spec| spec.name == name)
}

fn is_non_empty_minerva_path(path: &str) -> bool {
    !path.trim().trim_matches('/').is_empty()
}

/// Return `true` if the console has at least one non-empty Minerva path.
pub fn has_minerva_paths(entry: &ConsoleEntry) -> bool {
    if entry
        .minerva_path
        .as_deref()
        .is_some_and(is_non_empty_minerva_path)
    {
        return true;
    }
    entry
        .minerva_paths
        .iter()
        .any(|value| is_non_empty_minerva_path(value))
}

fn slug_field_present(entry: &ConsoleEntry, field: &str) -> bool {
    let value = match field {
        "minerva_path" => entry.minerva_path.as_deref(),
        "archive_org_identifier" => entry.archive_org_identifier.as_deref(),
        "romsfun_slug" => entry.romsfun_slug.as_deref(),
        "romsretro_slug" => entry.romsretro_slug.as_deref(),
        "coolrom_slug" => entry.coolrom_slug.as_deref(),
        "vimm_slug" => entry.vimm_slug.as_deref(),
        _ => None,
    };
    value.is_some_and(|s| !s.is_empty())
}

/// Return whether a source adapter can serve the given console entry.
pub fn source_supports_console(spec: &SourceSpec, entry: &ConsoleEntry) -> bool {
    if spec.is_minerva {
        return has_minerva_paths(entry);
    }
    if let Some(slug_field) = spec.slug_field {
        return slug_field_present(entry, slug_field);
    }
    spec.consoles.contains(&entry.shortname.as_str())
}

fn torrent_mode_label(mode: TorrentMode) -> &'static str {
    match mode {
        TorrentMode::Managed => "managed",
        TorrentMode::Existing => "existing",
        TorrentMode::Disabled => "disabled",
    }
}

/// Return deduplicated source labels supported for a console entry.
///
/// Mirrors Python's `available_sources` for CLI table (`display = false`) and
/// TUI/display (`display = true`) parity.
pub fn available_sources(
    entry: &ConsoleEntry,
    display: bool,
    torrent_mode: Option<TorrentMode>,
) -> Vec<String> {
    let mut labels = Vec::new();
    let mut seen = HashSet::new();

    for spec in SOURCE_SPECS {
        if display && spec.transport == Transport::Torrent {
            continue;
        }
        if !source_supports_console(spec, entry) {
            continue;
        }
        let raw_label = if display {
            spec.display_label
        } else {
            spec.cli_label
        };
        let label = if raw_label.is_empty() {
            spec.name
        } else {
            raw_label
        };
        if seen.insert(label.to_string()) {
            labels.push(label.to_string());
        }
    }

    if display
        && let Some(mode) = torrent_mode
        && mode != TorrentMode::Disabled
        && has_minerva_paths(entry)
    {
        let torrent_label = format!("Torrent ({})", torrent_mode_label(mode));
        if seen.insert(torrent_label.clone()) {
            labels.push(torrent_label);
        }
    }

    labels
}

/// Return `true` if a supported console has at least one configured provider.
pub fn has_browse_provider(entry: &ConsoleEntry) -> bool {
    if !is_supported_class(&entry.class) {
        return false;
    }
    SOURCE_SPECS
        .iter()
        .any(|spec| source_supports_console(spec, entry))
}

/// Return `true` if `name` refers to a torrent-backed source adapter.
pub fn is_torrent_source(name: &str) -> bool {
    source_spec(name).is_some_and(|spec| spec.transport == Transport::Torrent)
}

/// Return `true` if an empty catalog/lookup result from `name` is authoritative
/// for `entry` (i.e. an authoritative Minerva source on a Minerva-backed console).
pub fn is_authoritative_empty(name: &str, entry: &ConsoleEntry) -> bool {
    source_spec(name).is_some_and(|spec| spec.authoritative_minerva) && has_minerva_paths(entry)
}

/// Shared construction options for [`instantiate_source`] and [`instantiate_download_source`].
#[derive(Debug, Clone)]
pub struct SourceBuildOptions {
    pub allow_torrent: bool,
    pub http_client: Option<HttpClient>,
    pub shared_telegram_feed: Option<SharedTelegramFeed>,
    pub exclude_keywords: Vec<String>,
}

impl Default for SourceBuildOptions {
    fn default() -> Self {
        Self {
            allow_torrent: true,
            http_client: None,
            shared_telegram_feed: None,
            exclude_keywords: Vec::new(),
        }
    }
}

/// Instantiate any registered source adapter (catalog or download) by name.
pub fn instantiate_source(
    name: &str,
    entry: &ConsoleEntry,
    opts: &SourceBuildOptions,
) -> Option<Arc<dyn SourceAdapter>> {
    match name {
        "minerva_http" => {
            let mut src = match &opts.http_client {
                Some(client) => MinervaHttpSource::with_client_and_base_url(
                    entry.clone(),
                    client.clone(),
                    MINERVA_BROWSE_BASE_URL,
                ),
                None => MinervaHttpSource::new(entry.clone()),
            };
            if !opts.exclude_keywords.is_empty() {
                src = src.with_exclude_keywords(opts.exclude_keywords.clone());
            }
            Some(Arc::new(src))
        }
        "minerva_torrent" => {
            let src = match &opts.http_client {
                Some(client) => MinervaTorrentSource::with_client_and_base_url(
                    entry.clone(),
                    opts.allow_torrent,
                    client.clone(),
                    MINERVA_BROWSE_BASE_URL,
                    MINERVA_ASSETS_BASE_URL,
                ),
                None => MinervaTorrentSource::new(entry.clone(), opts.allow_torrent),
            };
            Some(Arc::new(src))
        }
        "archive_org" => {
            let mut src = match &opts.http_client {
                Some(client) => ArchiveOrgSource::with_client_and_base_url(
                    entry.clone(),
                    client.clone(),
                    ARCHIVE_ORG_METADATA_BASE_URL,
                    ARCHIVE_ORG_DOWNLOAD_BASE_URL,
                ),
                None => ArchiveOrgSource::new(entry.clone()),
            };
            if !opts.exclude_keywords.is_empty() {
                src = src.with_exclude_keywords(opts.exclude_keywords.clone());
            }
            Some(Arc::new(src))
        }
        "romsfun" => {
            let mut src = RomsfunSource::new(entry.clone());
            if let Some(client) = &opts.http_client {
                src = src.with_client(client.clone());
            }
            Some(Arc::new(src))
        }
        "romsretro" => {
            let mut src = RomsretroSource::new(entry.clone());
            if let Some(client) = &opts.http_client {
                src = src.with_client(client.clone());
            }
            Some(Arc::new(src))
        }
        "coolrom" => {
            let mut src = CoolRomSource::new(entry.clone());
            if let Some(client) = &opts.http_client {
                src = src.with_client(client.clone());
            }
            Some(Arc::new(src))
        }
        "vimm" => {
            let mut src = VimmSource::new(entry.clone());
            if let Some(client) = &opts.http_client {
                src = src.with_client(client.clone());
            }
            Some(Arc::new(src))
        }
        "romsim" => {
            let mut src = RomsimSource::new(entry.clone());
            if let Some(client) = &opts.http_client {
                src = src.with_client(client.clone());
            }
            Some(Arc::new(src))
        }
        "romslab" => {
            let mut src = RomsLabSource::new(entry.clone());
            if let Some(client) = &opts.http_client {
                src = src.with_client(client.clone());
            }
            Some(Arc::new(src))
        }
        "telegram" => {
            let mut src = match &opts.http_client {
                Some(client) => TelegramSwitchSource::with_client(entry.clone(), client.clone()),
                None => TelegramSwitchSource::new(entry.clone()),
            };
            if let Some(feed) = &opts.shared_telegram_feed {
                src = src.with_shared_feed(feed.clone());
            }
            Some(Arc::new(src))
        }
        _ => None,
    }
}

/// Instantiate a download-capable source adapter by name.
///
/// Returns `None` for unknown sources or catalog-only sources (`coolrom`, `vimm`).
pub fn instantiate_download_source(
    name: &str,
    entry: &ConsoleEntry,
    opts: &SourceBuildOptions,
) -> Option<Arc<dyn SourceAdapter>> {
    let spec = source_spec(name)?;
    if !spec.download_supported {
        return None;
    }
    instantiate_source(name, entry, opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_entry(shortname: &str, class: &str) -> ConsoleEntry {
        ConsoleEntry {
            shortname: shortname.to_string(),
            display_name: shortname.to_uppercase(),
            class: class.to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".zip".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    #[test]
    fn source_specs_order_matches_python() {
        let names: Vec<&str> = SOURCE_SPECS.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "minerva_http",
                "minerva_torrent",
                "archive_org",
                "romsfun",
                "romsretro",
                "coolrom",
                "vimm",
                "romsim",
                "romslab",
                "telegram",
            ]
        );
        assert!(source_spec("minerva_http").is_some());
        assert!(source_spec("nonexistent").is_none());
    }

    #[test]
    fn has_minerva_paths_handles_primary_supplements_and_slashes() {
        let mut entry = blank_entry("snes", "A");
        assert!(!has_minerva_paths(&entry));

        entry.minerva_path = Some("   ///  ".to_string());
        assert!(!has_minerva_paths(&entry));

        entry.minerva_paths = vec!["/".to_string(), "  ".to_string()];
        assert!(!has_minerva_paths(&entry));

        entry
            .minerva_paths
            .push("No-Intro/Nintendo - SNES".to_string());
        assert!(has_minerva_paths(&entry));

        entry.minerva_paths.clear();
        entry.minerva_path = Some("No-Intro/Nintendo - SNES".to_string());
        assert!(has_minerva_paths(&entry));
    }

    #[test]
    fn available_sources_cli_and_display_modes() {
        let mut snes = blank_entry("snes", "A");
        snes.minerva_path = Some("No-Intro/Nintendo - SNES".to_string());
        snes.archive_org_identifier = Some("snes-pack".to_string());
        snes.romsfun_slug = Some("super-nintendo".to_string());
        snes.romsretro_slug = Some("super-nintendo".to_string());
        snes.coolrom_slug = Some("snes".to_string());
        snes.vimm_slug = Some("SNES".to_string());

        // CLI mode deduplicates minerva_http + minerva_torrent -> single "minerva"
        assert_eq!(
            available_sources(&snes, false, None),
            vec![
                "minerva",
                "archive_org",
                "romsfun",
                "romsretro",
                "coolrom",
                "vimm",
            ]
        );

        // Display mode without torrent_mode omits torrent
        assert_eq!(
            available_sources(&snes, true, None),
            vec![
                "Minerva",
                "Archive.org",
                "RomsFun",
                "RomsRetro",
                "CoolROM",
                "Vimm"
            ]
        );

        // Display mode with Disabled torrent_mode omits torrent
        assert_eq!(
            available_sources(&snes, true, Some(TorrentMode::Disabled)),
            vec![
                "Minerva",
                "Archive.org",
                "RomsFun",
                "RomsRetro",
                "CoolROM",
                "Vimm"
            ]
        );

        // Display mode with Managed / Existing appends formatted Torrent label
        assert_eq!(
            available_sources(&snes, true, Some(TorrentMode::Managed)),
            vec![
                "Minerva",
                "Archive.org",
                "RomsFun",
                "RomsRetro",
                "CoolROM",
                "Vimm",
                "Torrent (managed)",
            ]
        );
        assert_eq!(
            available_sources(&snes, true, Some(TorrentMode::Existing)),
            vec![
                "Minerva",
                "Archive.org",
                "RomsFun",
                "RomsRetro",
                "CoolROM",
                "Vimm",
                "Torrent (existing)",
            ]
        );

        // Switch console uses console-allowlist sources
        let switch = blank_entry("switch", "C");
        assert_eq!(
            available_sources(&switch, false, None),
            vec!["romsim", "romslab", "telegram"]
        );
        assert_eq!(
            available_sources(&switch, true, Some(TorrentMode::Managed)),
            vec!["RomsIM", "RomsLab", "Telegram"]
        );

        let ps5 = blank_entry("ps5", "C");
        assert_eq!(available_sources(&ps5, false, None), vec!["romslab"]);
    }

    #[test]
    fn has_browse_provider_checks_class_and_providers() {
        let mut entry = blank_entry("snes", "A");
        assert!(!has_browse_provider(&entry));

        entry.minerva_path = Some("No-Intro/SNES".to_string());
        assert!(has_browse_provider(&entry));

        // Unsupported class returns false even with providers configured
        entry.class = "D".to_string();
        assert!(!has_browse_provider(&entry));

        // Class C Switch has romsim/romslab/telegram
        let switch = blank_entry("switch", "C");
        assert!(has_browse_provider(&switch));
    }

    #[test]
    fn is_torrent_source_and_authoritative_empty() {
        assert!(is_torrent_source("minerva_torrent"));
        assert!(!is_torrent_source("minerva_http"));
        assert!(!is_torrent_source("archive_org"));
        assert!(!is_torrent_source("unknown"));

        let mut entry = blank_entry("gba", "A");
        assert!(!is_authoritative_empty("minerva_http", &entry));
        assert!(!is_authoritative_empty("minerva_torrent", &entry));

        entry.minerva_path = Some("No-Intro/GBA".to_string());
        assert!(is_authoritative_empty("minerva_http", &entry));
        assert!(is_authoritative_empty("minerva_torrent", &entry));
        assert!(!is_authoritative_empty("archive_org", &entry));
        assert!(!is_authoritative_empty("unknown", &entry));
    }

    #[test]
    fn instantiate_all_ten_sources_and_download_filtering() {
        let mut entry = blank_entry("switch", "C");
        entry.minerva_path = Some("No-Intro/Test".to_string());
        entry.archive_org_identifier = Some("test-archive".to_string());
        entry.romsfun_slug = Some("nintendo-switch".to_string());
        entry.romsretro_slug = Some("nintendo-switch".to_string());
        entry.coolrom_slug = Some("switch".to_string());
        entry.vimm_slug = Some("Switch".to_string());

        let opts = SourceBuildOptions {
            allow_torrent: false,
            http_client: Some(HttpClient::new().expect("http client")),
            shared_telegram_feed: Some(SharedTelegramFeed::new()),
            exclude_keywords: vec!["(Demo)".to_string()],
        };

        for spec in SOURCE_SPECS {
            let adapter = instantiate_source(spec.name, &entry, &opts)
                .unwrap_or_else(|| panic!("expected source {} to instantiate", spec.name));
            assert_eq!(adapter.name(), spec.name);

            let dl_adapter = instantiate_download_source(spec.name, &entry, &opts);
            if spec.download_supported {
                let dl = dl_adapter.unwrap_or_else(|| {
                    panic!("expected download source {} to instantiate", spec.name)
                });
                assert_eq!(dl.name(), spec.name);
            } else {
                assert!(
                    dl_adapter.is_none(),
                    "catalog-only source {} must not instantiate as download source",
                    spec.name
                );
            }
        }

        assert!(instantiate_source("unknown", &entry, &opts).is_none());
        assert!(instantiate_download_source("unknown", &entry, &opts).is_none());
    }
}
