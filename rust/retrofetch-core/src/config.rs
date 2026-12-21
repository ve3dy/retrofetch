//! Configuration, console catalog metadata, overrides, and lossless YAML patching.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use yaml_edit::{Document, ScalarValue, YamlValue};

use crate::fs_util::atomic_write_text;
use crate::resources::{self, BUNDLED_CONSOLES_YML};

/// Console classes supported for automated ROM fetching.
pub const SUPPORTED_CLASSES: &[&str] = &["A", "B", "C"];

/// Return `true` if `klass` is one of [`SUPPORTED_CLASSES`].
pub fn is_supported_class(klass: &str) -> bool {
    SUPPORTED_CLASSES.contains(&klass)
}

/// Short, user-facing media/era label for a console class code (`A`/`B`/`C`/etc.).
#[must_use]
pub fn class_short_label(klass: &str) -> &'static str {
    match klass.trim().to_ascii_uppercase().as_str() {
        "A" => "Cartridge",
        "B" => "Disc",
        "C" => "Modern",
        "D" => "Arcade",
        "E" => "Computer",
        "F" => "Other",
        _ => "Other",
    }
}

/// Full, self-explanatory media/era name for a console class code.
#[must_use]
pub fn class_full_label(klass: &str) -> &'static str {
    match klass.trim().to_ascii_uppercase().as_str() {
        "A" => "Cartridge & Handheld",
        "B" => "Optical Disc",
        "C" => "Modern Systems",
        "D" => "Arcade Romsets",
        "E" => "Home Computers",
        "F" => "Homebrew & Mobile",
        _ => "Other",
    }
}

/// Typical per-game size estimate shown as user guidance in TUI headers and help.
#[must_use]
pub fn class_size_hint(klass: &str) -> &'static str {
    match klass.trim().to_ascii_uppercase().as_str() {
        "A" => "~4 MB/game",
        "B" => "~700 MB/game",
        "C" => "~4 GB/game",
        _ => "",
    }
}

/// Normalize either a canonical class code (`A`–`F`) or a friendly alias
/// (`cart`/`cartridge`, `disc`/`cd`/`optical`, `modern`, `arcade`, `computer`)
/// into the canonical uppercase class code used in `consoles.yml`.
#[must_use]
pub fn resolve_class_alias(input: &str) -> String {
    match input.trim().to_ascii_lowercase().as_str() {
        "a" | "cart" | "cartridge" | "cartridges" | "handheld" | "handhelds" => "A".to_string(),
        "b" | "disc" | "discs" | "disk" | "cd" | "optical" => "B".to_string(),
        "c" | "modern" | "hd" => "C".to_string(),
        "d" | "arcade" => "D".to_string(),
        "e" | "computer" | "computers" | "pc" => "E".to_string(),
        "f" | "other" | "homebrew" | "mobile" => "F".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

/// Errors raised when loading, validating, or patching user/console YAML configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Config file not found: {0}. Run 'retrofetch init' to create a default.")]
    NotFound(PathBuf),
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid YAML in {path}: {message}")]
    Yaml { path: PathBuf, message: String },
    #[error("config validation failed in {path}: {message}")]
    Validation { path: PathBuf, message: String },
}

/// Local qBittorrent integration mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentMode {
    #[default]
    Managed,
    Existing,
    Disabled,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn default_bios_root() -> PathBuf {
    PathBuf::from("BIOS")
}

fn default_cache_dir() -> PathBuf {
    PathBuf::from(".cache")
}

fn default_log_file() -> PathBuf {
    PathBuf::from("retrofetch.log")
}

fn default_limit() -> usize {
    75
}

fn default_region_priority() -> Vec<String> {
    vec![
        "USA".into(),
        "World".into(),
        "Europe".into(),
        "Japan".into(),
    ]
}

fn default_exclude_keywords() -> Vec<String> {
    vec![
        "(Beta)".into(),
        "(Proto)".into(),
        "(Demo)".into(),
        "(Sample)".into(),
        "(Kiosk)".into(),
        "(Trade Demo)".into(),
    ]
}

fn default_max_concurrent_downloads() -> usize {
    3
}

fn default_qbittorrent_url() -> String {
    "http://127.0.0.1:8080".into()
}

fn default_source_fallback_by_class() -> IndexMap<String, Vec<String>> {
    let mut map = IndexMap::new();
    map.insert(
        "A".into(),
        vec![
            "minerva_torrent".into(),
            "archive_org".into(),
            "romsfun".into(),
            "romsretro".into(),
        ],
    );
    map.insert(
        "B".into(),
        vec![
            "minerva_torrent".into(),
            "archive_org".into(),
            "romsretro".into(),
        ],
    );
    map.insert(
        "C".into(),
        vec![
            "minerva_torrent".into(),
            "archive_org".into(),
            "romsim".into(),
            "romslab".into(),
            "telegram".into(),
            "romsfun".into(),
            "romsretro".into(),
        ],
    );
    map
}

fn default_ranking_sources_by_class() -> IndexMap<String, Vec<String>> {
    let mut map = IndexMap::new();
    map.insert(
        "A".into(),
        vec![
            "minerva_http".into(),
            "archive_org".into(),
            "romsfun".into(),
            "romsretro".into(),
        ],
    );
    map.insert(
        "B".into(),
        vec![
            "minerva_http".into(),
            "archive_org".into(),
            "romsretro".into(),
        ],
    );
    map.insert(
        "C".into(),
        vec![
            "minerva_http".into(),
            "archive_org".into(),
            "telegram".into(),
            "romslab".into(),
            "romsim".into(),
            "romsfun".into(),
            "romsretro".into(),
        ],
    );
    map
}

/// Top-level Retrofetch user configuration (`config.yml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub roms_root: PathBuf,
    #[serde(default = "default_bios_root")]
    pub bios_root: PathBuf,
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,
    #[serde(default = "default_log_file")]
    pub log_file: PathBuf,
    #[serde(default = "default_limit")]
    pub default_limit: usize,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_region_priority")]
    pub region_priority: Vec<String>,
    #[serde(default = "default_exclude_keywords")]
    pub exclude_keywords: Vec<String>,
    #[serde(default)]
    pub max_game_size_gb: Option<f64>,
    #[serde(default = "default_max_concurrent_downloads")]
    pub max_concurrent_downloads: usize,
    #[serde(default)]
    pub extract_archives: bool,
    #[serde(default)]
    pub torrent_mode: TorrentMode,
    #[serde(default)]
    pub qbittorrent_path: Option<PathBuf>,
    #[serde(default = "default_qbittorrent_url")]
    pub qbittorrent_url: String,
    #[serde(default = "default_source_fallback_by_class")]
    pub source_fallback_by_class: IndexMap<String, Vec<String>>,
    #[serde(default = "default_ranking_sources_by_class")]
    pub ranking_sources_by_class: IndexMap<String, Vec<String>>,
}

impl Config {
    /// Validate range constraints matching Python's Pydantic schema.
    pub fn validate(&self, path: &Path) -> Result<(), ConfigError> {
        let mut errors: Vec<String> = Vec::new();
        if !(1..=1000).contains(&self.default_limit) {
            errors.push(format!(
                "default_limit: must be between 1 and 1000, got {}",
                self.default_limit
            ));
        }
        if !(1..=16).contains(&self.max_concurrent_downloads) {
            errors.push(format!(
                "max_concurrent_downloads: must be between 1 and 16, got {}",
                self.max_concurrent_downloads
            ));
        }
        if !errors.is_empty() {
            return Err(ConfigError::Validation {
                path: path.to_path_buf(),
                message: errors.join("; "),
            });
        }
        Ok(())
    }
}

/// A single console entry from `consoles.yml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub shortname: String,
    pub display_name: String,
    #[serde(rename = "class")]
    pub class: String,
    #[serde(default)]
    pub igdb_platform_id: Option<i64>,
    #[serde(default)]
    pub dat_system: Option<String>,
    #[serde(default)]
    pub minerva_path: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub minerva_paths: Vec<String>,
    #[serde(default)]
    pub archive_org_identifier: Option<String>,
    #[serde(default)]
    pub romsfun_slug: Option<String>,
    #[serde(default)]
    pub romsretro_slug: Option<String>,
    #[serde(default)]
    pub coolrom_slug: Option<String>,
    #[serde(default)]
    pub vimm_slug: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub cd_based: bool,
    #[serde(default)]
    pub region_alias_of: Option<String>,
    #[serde(default)]
    pub region_filter: Option<Vec<String>>,
    #[serde(default)]
    pub skip_reason: Option<String>,
}

impl ConsoleEntry {
    /// Return `true` if this console defines at least one Minerva archive path.
    pub fn has_minerva_paths(&self) -> bool {
        self.minerva_path
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self.minerva_paths.iter().any(|s| !s.trim().is_empty())
    }
}

/// Top-level `consoles.yml` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolesFile {
    pub consoles: Vec<ConsoleEntry>,
}

/// Per-console override settings from `overrides.yml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleOverride {
    #[serde(default, deserialize_with = "null_as_default")]
    pub include: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub region_priority: Option<Vec<String>>,
}

/// Map from console shortname to its [`ConsoleOverride`].
pub type OverridesMap = IndexMap<String, ConsoleOverride>;

#[derive(Debug, Deserialize)]
struct OverridesFile {
    #[serde(default, deserialize_with = "null_as_default")]
    consoles: IndexMap<String, Option<ConsoleOverride>>,
}

/// Writable per-user configuration directory.
pub fn user_config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.is_empty()
        {
            return PathBuf::from(local).join("Retrofetch");
        }
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.join("AppData").join("Local").join("Retrofetch")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("retrofetch");
        }
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.join(".config").join("retrofetch")
    }
}

/// Default per-user `config.yml` path.
pub fn user_config_path() -> PathBuf {
    user_config_dir().join("config.yml")
}

/// Default ROM library root directory (`~/Retrofetch/ROMs`).
pub fn default_library_root() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Retrofetch")
        .join("ROMs")
}

/// Resolve a data file or directory, preferring CWD override before bundled lookup.
pub fn resolve_data_path(name: &str) -> io::Result<PathBuf> {
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join(name);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    resources::find_data_file(name)
}

/// Resolve `config.yml` using explicit path, then `./config.yml`, then user config path.
pub fn resolve_config_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    let local = PathBuf::from("config.yml");
    if local.exists() {
        return local;
    }
    let user_cfg = user_config_path();
    if user_cfg.exists() {
        return user_cfg;
    }
    local
}

/// Load and validate `config.yml` from `path`.
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    if !path.exists() {
        return Err(ConfigError::NotFound(path.to_path_buf()));
    }
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let cfg: Config = serde_saphyr::from_str(&text).map_err(|e| ConfigError::Yaml {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    cfg.validate(path)?;
    Ok(cfg)
}

/// Parse a `consoles.yml` string into a [`ConsolesFile`].
pub fn load_consoles_from_str(yaml: &str) -> Result<ConsolesFile, ConfigError> {
    serde_saphyr::from_str(yaml).map_err(|e| ConfigError::Yaml {
        path: PathBuf::from("<consoles.yml>"),
        message: e.to_string(),
    })
}

/// Load `consoles.yml` from an explicit filesystem path.
pub fn load_consoles(path: &Path) -> Result<ConsolesFile, ConfigError> {
    if !path.exists() {
        return Err(ConfigError::NotFound(path.to_path_buf()));
    }
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_saphyr::from_str(&text).map_err(|e| ConfigError::Yaml {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

/// Load `consoles.yml` from CWD/exe/repo override if present, falling back to the embedded default.
pub fn load_consoles_default() -> Result<ConsolesFile, ConfigError> {
    if let Ok(path) = resolve_data_path("consoles.yml")
        && path.is_file()
    {
        return load_consoles(&path);
    }
    load_consoles_from_str(BUNDLED_CONSOLES_YML)
}

/// Load `overrides.yml` from `path`. Returns an empty map if the file does not exist.
pub fn load_overrides(path: &Path) -> Result<OverridesMap, ConfigError> {
    if !path.exists() {
        return Ok(OverridesMap::new());
    }
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if text.trim().is_empty() {
        return Ok(OverridesMap::new());
    }
    let parsed: OverridesFile = serde_saphyr::from_str(&text).map_err(|e| ConfigError::Yaml {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    let mut result = OverridesMap::new();
    for (k, v) in parsed.consoles {
        result.insert(k, v.unwrap_or_default());
    }
    Ok(result)
}

fn json_to_yaml_value(value: &serde_json::Value) -> YamlValue {
    match value {
        serde_json::Value::Null => YamlValue::scalar(ScalarValue::null()),
        serde_json::Value::Bool(b) => YamlValue::scalar(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                YamlValue::scalar(i)
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    YamlValue::scalar(i)
                } else {
                    YamlValue::scalar(ScalarValue::string(u.to_string()))
                }
            } else if let Some(f) = n.as_f64() {
                YamlValue::scalar(f)
            } else {
                YamlValue::scalar(ScalarValue::string(n.to_string()))
            }
        }
        serde_json::Value::String(s) => YamlValue::scalar(ScalarValue::string(s.clone())),
        serde_json::Value::Array(items) => {
            YamlValue::Sequence(items.iter().map(json_to_yaml_value).collect())
        }
        serde_json::Value::Object(map) => {
            let pairs: BTreeMap<String, YamlValue> = map
                .iter()
                .map(|(k, v)| (k.clone(), json_to_yaml_value(v)))
                .collect();
            YamlValue::Mapping(pairs)
        }
    }
}

fn normalize_yaml_output(raw: &str) -> String {
    let lf = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = lf.split('\n').map(|line| line.trim_end()).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }
}

/// Losslessly patch top-level keys in `config.yml` while preserving comments and formatting.
///
/// Output is normalized to LF line endings with no trailing spaces and a single trailing newline,
/// written atomically with `fsync`.
pub fn save_config_patch(
    path: &Path,
    patch: &IndexMap<String, serde_json::Value>,
) -> Result<(), ConfigError> {
    let existing = if path.exists() {
        fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?
    } else {
        String::new()
    };

    let doc = if existing.trim().is_empty() {
        Document::from_str("{}\n").map_err(|e| ConfigError::Yaml {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?
    } else {
        Document::from_str(&existing).map_err(|e| ConfigError::Yaml {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?
    };

    let mapping = doc.as_mapping().ok_or_else(|| ConfigError::Yaml {
        path: path.to_path_buf(),
        message: "top-level YAML document is not a mapping".into(),
    })?;
    for (key, value) in patch {
        mapping.set(key.as_str(), json_to_yaml_value(value));
    }

    let rendered = normalize_yaml_output(&doc.to_string());
    atomic_write_text(path, &rendered, true).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Losslessly patch a single console's entry under `consoles:` in `overrides.yml`.
///
/// Preserves existing comments and sibling console entries, normalizes to LF with a single
/// trailing newline, and writes atomically with `fsync`.
pub fn save_overrides_patch(
    path: &Path,
    console: &str,
    ov: &ConsoleOverride,
) -> Result<(), ConfigError> {
    let existing = if path.exists() {
        fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?
    } else {
        "consoles:\n".to_owned()
    };

    let doc = if existing.trim().is_empty() {
        Document::from_str("consoles: {}\n").map_err(|e| ConfigError::Yaml {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?
    } else {
        Document::from_str(&existing).map_err(|e| ConfigError::Yaml {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?
    };

    let root = doc.as_mapping().ok_or_else(|| ConfigError::Yaml {
        path: path.to_path_buf(),
        message: "top-level overrides YAML document is not a mapping".into(),
    })?;
    let consoles_map = match root.get_mapping("consoles") {
        Some(m) => m,
        None => {
            root.set("consoles", YamlValue::mapping());
            root.get_mapping("consoles")
                .ok_or_else(|| ConfigError::Yaml {
                    path: path.to_path_buf(),
                    message: "failed to create 'consoles' mapping".into(),
                })?
        }
    };

    let mut pairs: BTreeMap<String, YamlValue> = BTreeMap::new();
    if !ov.include.is_empty() {
        pairs.insert(
            "include".into(),
            YamlValue::Sequence(
                ov.include
                    .iter()
                    .map(|s| YamlValue::scalar(ScalarValue::string(s.clone())))
                    .collect(),
            ),
        );
    }
    if !ov.exclude.is_empty() {
        pairs.insert(
            "exclude".into(),
            YamlValue::Sequence(
                ov.exclude
                    .iter()
                    .map(|s| YamlValue::scalar(ScalarValue::string(s.clone())))
                    .collect(),
            ),
        );
    }
    if let Some(limit) = ov.limit {
        pairs.insert("limit".into(), YamlValue::scalar(limit as i64));
    }
    if let Some(rp) = &ov.region_priority {
        pairs.insert(
            "region_priority".into(),
            YamlValue::Sequence(
                rp.iter()
                    .map(|s| YamlValue::scalar(ScalarValue::string(s.clone())))
                    .collect(),
            ),
        );
    }

    if pairs.is_empty() {
        consoles_map.remove(console);
    } else {
        consoles_map.set(console, YamlValue::Mapping(pairs));
    }

    let rendered = normalize_yaml_output(&doc.to_string());
    atomic_write_text(path, &rendered, true).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::BUNDLED_CONFIG_EXAMPLE;
    use tempfile::TempDir;

    #[test]
    fn bundled_consoles_yml_parses_all_entries_cleanly() {
        let parsed = load_consoles_from_str(BUNDLED_CONSOLES_YML).unwrap();
        assert!(
            parsed.consoles.len() >= 150,
            "expected 150+ consoles, got {}",
            parsed.consoles.len()
        );
        let nes = parsed
            .consoles
            .iter()
            .find(|c| c.shortname == "nes")
            .expect("nes entry missing");
        assert_eq!(nes.class, "A");
        assert!(is_supported_class(&nes.class));
        assert!(!is_supported_class("E"));
    }

    #[test]
    fn bundled_config_example_loads_and_validates() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.yml");
        fs::write(&cfg_path, BUNDLED_CONFIG_EXAMPLE).unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        assert_eq!(cfg.default_limit, 75);
        assert_eq!(cfg.max_concurrent_downloads, 3);
        assert_eq!(cfg.torrent_mode, TorrentMode::Managed);
        assert_eq!(cfg.roms_root, PathBuf::from("ROMs"));
    }

    #[test]
    fn config_validation_rejects_out_of_range_limits() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.yml");
        fs::write(&cfg_path, "roms_root: ROMs\ndefault_limit: 0\n").unwrap();
        let err = load_config(&cfg_path).unwrap_err();
        assert!(matches!(err, ConfigError::Validation { .. }));
    }

    #[test]
    fn save_config_patch_preserves_comments_and_normalizes_lf() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.yml");
        let original = "# Top comment\r\nroms_root: \"ROMs\"\r\n# Keep archives\r\nextract_archives: false\r\ndefault_limit: 75\r\n";
        fs::write(&cfg_path, original).unwrap();

        let mut patch = IndexMap::new();
        patch.insert("default_limit".into(), serde_json::json!(100));
        patch.insert("extract_archives".into(), serde_json::json!(true));
        save_config_patch(&cfg_path, &patch).unwrap();

        let updated_text = fs::read_to_string(&cfg_path).unwrap();
        assert!(!updated_text.contains('\r'));
        assert!(updated_text.ends_with('\n'));
        assert!(!updated_text.ends_with("\n\n"));
        assert!(updated_text.contains("# Top comment"));
        assert!(updated_text.contains("# Keep archives"));

        let reloaded = load_config(&cfg_path).unwrap();
        assert_eq!(reloaded.default_limit, 100);
        assert!(reloaded.extract_archives);
    }

    #[test]
    fn save_overrides_patch_preserves_comments_and_round_trips() {
        let dir = TempDir::new().unwrap();
        let ov_path = dir.path().join("overrides.yml");
        let original = "# Overrides header\nconsoles:\n  nes:\n    # NES note\n    limit: 50\n";
        fs::write(&ov_path, original).unwrap();

        let snes_ov = ConsoleOverride {
            include: vec!["Chrono Trigger".into()],
            exclude: vec!["Bad Game".into()],
            limit: Some(25),
            region_priority: Some(vec!["USA".into(), "Japan".into()]),
        };
        save_overrides_patch(&ov_path, "snes", &snes_ov).unwrap();

        let text = fs::read_to_string(&ov_path).unwrap();
        assert!(text.contains("# Overrides header"));
        assert!(text.contains("# NES note"));
        assert!(text.ends_with('\n'));

        let loaded = load_overrides(&ov_path).unwrap();
        assert_eq!(loaded.get("nes").unwrap().limit, Some(50));
        assert_eq!(loaded.get("snes").unwrap(), &snes_ov);
    }

    #[test]
    fn class_labels_and_aliases_are_self_explanatory() {
        assert_eq!(class_short_label("A"), "Cartridge");
        assert_eq!(class_short_label("B"), "Disc");
        assert_eq!(class_short_label("C"), "Modern");
        assert_eq!(class_full_label("A"), "Cartridge & Handheld");
        assert_eq!(class_full_label("B"), "Optical Disc");
        assert_eq!(class_full_label("C"), "Modern Systems");
        assert_eq!(class_size_hint("A"), "~4 MB/game");
        assert_eq!(class_size_hint("B"), "~700 MB/game");
        assert_eq!(class_size_hint("C"), "~4 GB/game");

        assert_eq!(resolve_class_alias("cart"), "A");
        assert_eq!(resolve_class_alias("Cartridge"), "A");
        assert_eq!(resolve_class_alias("disc"), "B");
        assert_eq!(resolve_class_alias("optical"), "B");
        assert_eq!(resolve_class_alias("modern"), "C");
        assert_eq!(resolve_class_alias("b"), "B");
    }
}
