//! Versioned wantlist disk & bounded LRU memory cache with stale-fetch invalidation.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::catalog::CATALOG_SCHEMA_VERSION;
use crate::config::{Config, ConsoleEntry, ConsoleOverride};
use crate::fs_util::{atomic_write_text, atomic_write_text_with_metadata, lock_sidecar};
pub use crate::ranker::project_wantlist_titles;

/// Default TTL (in hours) for cached wantlists.
pub const DEFAULT_TTL_HOURS: i64 = 24;

/// TTL (in hours) for empty-result markers so transient outages recover quickly.
pub const EMPTY_MARKER_TTL_HOURS: i64 = 2;

const MEM_CACHE_MAX: usize = 64;

type CacheKey = (PathBuf, String);
type StatSig = (i64, u32, u64);

#[derive(Default)]
struct FetchState {
    locks: HashMap<CacheKey, Arc<Mutex<()>>>,
    generations: HashMap<CacheKey, u64>,
}

static FETCH_STATE: LazyLock<Mutex<FetchState>> =
    LazyLock::new(|| Mutex::new(FetchState::default()));
static MEM_CACHE: LazyLock<Mutex<IndexMap<CacheKey, (StatSig, CachedWantlist)>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

/// A cached wantlist entry for a single console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedWantlist {
    pub console: String,
    pub titles: Vec<String>,
    pub cached_at: DateTime<Utc>,
    pub ttl_hours: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskWantlistPayload {
    schema_version: u32,
    cached_at: String,
    ttl_hours: i64,
    console: String,
    titles: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct EmptyMarkerPayload {
    schema_version: u32,
    recorded_at: String,
    ttl_hours: i64,
    console: String,
}

/// On-disk path for a console's wantlist JSON cache file.
pub fn cache_path(cache_dir: &Path, console_shortname: &str) -> PathBuf {
    cache_dir
        .join("wantlists")
        .join(format!("{console_shortname}.json"))
}

fn empty_marker_path(cache_dir: &Path, shortname: &str) -> PathBuf {
    cache_dir
        .join("empty_marks")
        .join(format!("{shortname}.json"))
}

fn cache_key(cache_dir: &Path, shortname: &str) -> CacheKey {
    let resolved = fs::canonicalize(cache_dir)
        .or_else(|_| std::path::absolute(cache_dir))
        .unwrap_or_else(|_| cache_dir.to_path_buf());
    (resolved, shortname.to_owned())
}

fn fetch_lock_for(key: &CacheKey) -> Arc<Mutex<()>> {
    let mut state = FETCH_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state
        .locks
        .entry(key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn current_generation(key: &CacheKey) -> u64 {
    let state = FETCH_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.generations.get(key).copied().unwrap_or(0)
}

fn stat_sig(meta: &Metadata) -> StatSig {
    let (secs, nanos) = match meta.modified() {
        Ok(mtime) => match mtime.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                (-(d.as_secs() as i64), d.subsec_nanos())
            }
        },
        Err(_) => (0, 0),
    };
    (secs, nanos, meta.len())
}

fn is_expired(entry: &CachedWantlist, now: DateTime<Utc>) -> bool {
    now > entry.cached_at + Duration::hours(entry.ttl_hours)
}

fn put_mem_cache(
    cache: &mut IndexMap<CacheKey, (StatSig, CachedWantlist)>,
    key: CacheKey,
    sig: StatSig,
    entry: CachedWantlist,
) {
    cache.shift_remove(&key);
    cache.insert(key, (sig, entry));
    while cache.len() > MEM_CACHE_MAX {
        cache.shift_remove_index(0);
    }
}

fn delete_cache_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        debug!(
            "wantlist_cache: failed to delete invalid cache {}: {err}",
            path.display()
        );
    }
}

fn parse_cached_str(text: &str) -> Option<CachedWantlist> {
    let raw: DiskWantlistPayload = serde_json::from_str(text).ok()?;
    if raw.schema_version != CATALOG_SCHEMA_VERSION {
        return None;
    }
    let dt = DateTime::parse_from_rfc3339(&raw.cached_at).ok()?;
    Some(CachedWantlist {
        console: raw.console,
        titles: raw.titles,
        cached_at: dt.with_timezone(&Utc),
        ttl_hours: raw.ttl_hours,
    })
}

/// Load a fresh cached wantlist from the LRU memory cache or disk.
///
/// Returns `None` if missing, corrupt, schema-mismatched, or expired (deleting stale files).
pub fn load_cached(cache_dir: &Path, shortname: &str) -> Option<CachedWantlist> {
    let path = cache_path(cache_dir, shortname);
    let key = cache_key(cache_dir, shortname);
    let generation = current_generation(&key);

    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            MEM_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shift_remove(&key);
            return None;
        }
        Err(err) => {
            debug!("wantlist_cache: stat failed for {shortname}: {err}");
            return None;
        }
    };
    let sig = stat_sig(&meta);

    let mem_hit = {
        let mut mem = MEM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, cached_entry)) = mem.get(&key)
            && *cached_sig == sig
        {
            let cloned = cached_entry.clone();
            // Promote to MRU.
            let val = mem.shift_remove(&key).expect("key exists");
            mem.insert(key.clone(), val);
            Some(cloned)
        } else {
            None
        }
    };

    if let Some(entry) = mem_hit {
        if is_expired(&entry, Utc::now()) {
            MEM_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shift_remove(&key);
            delete_cache_file(&path);
            return None;
        }
        return Some(entry);
    }

    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            MEM_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shift_remove(&key);
            return None;
        }
        Err(err) => {
            debug!("wantlist_cache: read failed for {shortname}: {err}");
            MEM_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shift_remove(&key);
            delete_cache_file(&path);
            return None;
        }
    };

    let Some(entry) = parse_cached_str(&text) else {
        MEM_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shift_remove(&key);
        delete_cache_file(&path);
        return None;
    };

    if is_expired(&entry, Utc::now()) {
        MEM_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shift_remove(&key);
        delete_cache_file(&path);
        return None;
    }

    let state = FETCH_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.generations.get(&key).copied().unwrap_or(0) != generation {
        return None;
    }
    let mut mem = MEM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    put_mem_cache(&mut mem, key, sig, entry.clone());
    Some(entry)
}

fn write_cached_inner(
    cache_dir: &Path,
    entry: &CachedWantlist,
    expected_generation: Option<u64>,
) -> io::Result<()> {
    let path = cache_path(cache_dir, &entry.console);
    let _sidecar = lock_sidecar(&path)?;

    let payload = DiskWantlistPayload {
        schema_version: CATALOG_SCHEMA_VERSION,
        cached_at: entry.cached_at.to_rfc3339(),
        ttl_hours: entry.ttl_hours,
        console: entry.console.clone(),
        titles: entry.titles.clone(),
    };
    let json = serde_json::to_string(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let meta = atomic_write_text_with_metadata(&path, &json, false)?;
    let sig = stat_sig(&meta);
    let key = cache_key(cache_dir, &entry.console);

    match expected_generation {
        None => {
            let mut mem = MEM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            put_mem_cache(&mut mem, key, sig, entry.clone());
        }
        Some(expected) => {
            let stale = {
                let state = FETCH_STATE.lock().unwrap_or_else(|e| e.into_inner());
                if state.generations.get(&key).copied().unwrap_or(0) != expected {
                    true
                } else {
                    let mut mem = MEM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                    put_mem_cache(&mut mem, key, sig, entry.clone());
                    false
                }
            };
            if stale {
                delete_cache_file(&path);
            }
        }
    }
    Ok(())
}

/// Atomically persist a [`CachedWantlist`] to disk and update the in-memory LRU cache.
pub fn save_cached(cache_dir: &Path, entry: &CachedWantlist) -> io::Result<()> {
    write_cached_inner(cache_dir, entry, None)
}

/// Invalidate a single console's wantlist cache (bumping generation, clearing memory, disk, and empty marker).
pub fn invalidate_cache(cache_dir: &Path, shortname: &str) {
    let key = cache_key(cache_dir, shortname);
    {
        let mut state = FETCH_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let generation = state.generations.entry(key.clone()).or_insert(0);
        *generation = generation.wrapping_add(1);
    }
    MEM_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shift_remove(&key);
    let path = cache_path(cache_dir, shortname);
    delete_cache_file(&path);
    clear_empty_marker(cache_dir, shortname);
}

/// Invalidate all wantlists and empty markers under `cache_dir`.
pub fn invalidate_all(cache_dir: &Path) {
    let resolved = fs::canonicalize(cache_dir)
        .or_else(|_| std::path::absolute(cache_dir))
        .unwrap_or_else(|_| cache_dir.to_path_buf());
    {
        let mut state = FETCH_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<CacheKey> = state
            .generations
            .keys()
            .chain(state.locks.keys())
            .filter(|(dir, _)| *dir == resolved)
            .cloned()
            .collect();
        for key in keys {
            let generation = state.generations.entry(key).or_insert(0);
            *generation = generation.wrapping_add(1);
        }
    }
    {
        let mut mem = MEM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        mem.retain(|(dir, _), _| *dir != resolved);
    }
    for subdir in ["wantlists", "empty_marks"] {
        let _ = fs::remove_dir_all(cache_dir.join(subdir));
    }
}

/// Record that a recent fetch for `shortname` returned zero titles.
pub fn mark_empty(cache_dir: &Path, shortname: &str) {
    let path = empty_marker_path(cache_dir, shortname);
    let payload = EmptyMarkerPayload {
        schema_version: CATALOG_SCHEMA_VERSION,
        recorded_at: Utc::now().to_rfc3339(),
        ttl_hours: EMPTY_MARKER_TTL_HOURS,
        console: shortname.to_owned(),
    };
    if let Ok(json) = serde_json::to_string(&payload)
        && let Err(err) = atomic_write_text(&path, &json, false)
    {
        debug!("wantlist_cache: mark_empty failed for {shortname}: {err}");
    }
}

/// Remove any empty-result marker for `shortname`.
pub fn clear_empty_marker(cache_dir: &Path, shortname: &str) {
    let path = empty_marker_path(cache_dir, shortname);
    delete_cache_file(&path);
}

/// Return `true` iff a fresh empty-result marker exists within its TTL.
pub fn is_recently_empty(cache_dir: &Path, shortname: &str) -> bool {
    let path = empty_marker_path(cache_dir, shortname);
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(raw) = serde_json::from_str::<EmptyMarkerPayload>(&text) else {
        delete_cache_file(&path);
        return false;
    };
    if raw.schema_version != CATALOG_SCHEMA_VERSION {
        delete_cache_file(&path);
        return false;
    }
    let Ok(recorded) = DateTime::parse_from_rfc3339(&raw.recorded_at) else {
        delete_cache_file(&path);
        return false;
    };
    let fresh = Utc::now() <= recorded.with_timezone(&Utc) + Duration::hours(raw.ttl_hours);
    if !fresh {
        delete_cache_file(&path);
    }
    fresh
}

/// Return `(titles, from_cache)` for `console_entry`, fetching via `fetcher` on cache miss or refresh.
///
/// Uses a per-key mutex and generation counter so concurrent fetches do not duplicate work and
/// stale fetches invalidated mid-flight never overwrite fresher cache state.
pub fn get_or_fetch_wantlist<F>(
    console_entry: &ConsoleEntry,
    overrides: Option<&ConsoleOverride>,
    config: &Config,
    limit: Option<usize>,
    force_refresh: bool,
    fetcher: F,
) -> (Vec<String>, bool)
where
    F: FnOnce(&ConsoleEntry, Option<&ConsoleOverride>, &Config) -> Vec<String>,
{
    let shortname = console_entry.shortname.as_str();
    let cache_dir = config.cache_dir.as_path();

    if !force_refresh && let Some(hit) = load_cached(cache_dir, shortname) {
        return (project_wantlist_titles(&hit.titles, overrides, limit), true);
    }

    let key = cache_key(cache_dir, shortname);
    let key_lock = fetch_lock_for(&key);
    let _guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());

    if !force_refresh && let Some(hit) = load_cached(cache_dir, shortname) {
        return (project_wantlist_titles(&hit.titles, overrides, limit), true);
    }

    let generation = current_generation(&key);

    let ranking_override = overrides.and_then(|ov| {
        ov.region_priority.as_ref().map(|rp| ConsoleOverride {
            region_priority: Some(rp.clone()),
            ..Default::default()
        })
    });

    let raw_titles = fetcher(console_entry, ranking_override.as_ref(), config);
    let titles: Vec<String> = raw_titles
        .into_iter()
        .map(|t| html_escape::decode_html_entities(&t).into_owned())
        .collect();

    let should_persist = generation == current_generation(&key);
    if should_persist {
        if !titles.is_empty() {
            clear_empty_marker(cache_dir, shortname);
            let entry = CachedWantlist {
                console: shortname.to_owned(),
                titles: titles.clone(),
                cached_at: Utc::now(),
                ttl_hours: DEFAULT_TTL_HOURS,
            };
            if let Err(err) = write_cached_inner(cache_dir, &entry, Some(generation)) {
                warn!("wantlist_cache: save failed for {shortname}: {err}");
            }
        } else {
            info!("wantlist_cache: empty result for {shortname} - recording short-lived marker");
            mark_empty(cache_dir, shortname);
        }
    }

    (project_wantlist_titles(&titles, overrides, limit), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TorrentMode;
    use tempfile::TempDir;

    fn test_config(cache_dir: &Path) -> Config {
        Config {
            roms_root: cache_dir.join("ROMs"),
            bios_root: cache_dir.join("BIOS"),
            cache_dir: cache_dir.to_path_buf(),
            log_file: cache_dir.join("retrofetch.log"),
            default_limit: 75,
            dry_run: false,
            region_priority: vec!["USA".into()],
            exclude_keywords: Vec::new(),
            max_game_size_gb: None,
            max_concurrent_downloads: 3,
            extract_archives: false,
            torrent_mode: TorrentMode::Disabled,
            qbittorrent_path: None,
            qbittorrent_url: "http://127.0.0.1:8080".into(),
            source_fallback_by_class: IndexMap::new(),
            ranking_sources_by_class: IndexMap::new(),
        }
    }

    fn test_console(shortname: &str) -> ConsoleEntry {
        ConsoleEntry {
            shortname: shortname.into(),
            display_name: shortname.to_uppercase(),
            class: "A".into(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: Vec::new(),
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    #[test]
    fn save_load_and_html_unescape_round_trip() {
        let dir = TempDir::new().unwrap();
        let cfg = test_config(dir.path());
        let console = test_console("nes");

        let (titles, from_cache) =
            get_or_fetch_wantlist(&console, None, &cfg, None, false, |_, _, _| {
                vec!["Chip &amp; Dale".into(), "Super Mario Bros.".into()]
            });
        assert!(!from_cache);
        assert_eq!(titles, vec!["Chip & Dale", "Super Mario Bros."]);

        let (titles2, from_cache2) =
            get_or_fetch_wantlist(&console, None, &cfg, Some(1), false, |_, _, _| {
                panic!("should not re-fetch on cache hit")
            });
        assert!(from_cache2);
        assert_eq!(titles2, vec!["Chip & Dale"]);
    }

    #[test]
    fn stale_fetch_invalidated_mid_flight_does_not_persist() {
        let dir = TempDir::new().unwrap();
        let cfg = test_config(dir.path());
        let console = test_console("snes");

        let (titles, from_cache) =
            get_or_fetch_wantlist(&console, None, &cfg, None, false, |_, _, _| {
                // Simulate invalidation while the fetch is in flight.
                invalidate_cache(dir.path(), "snes");
                vec!["Stale Game".into()]
            });
        assert!(!from_cache);
        assert_eq!(titles, vec!["Stale Game"]);
        // Must NOT have been persisted to disk or memory cache.
        assert!(load_cached(dir.path(), "snes").is_none());
        assert!(!cache_path(dir.path(), "snes").exists());
    }

    #[test]
    fn empty_result_records_marker_and_invalidation_clears_it() {
        let dir = TempDir::new().unwrap();
        let cfg = test_config(dir.path());
        let console = test_console("gba");

        let (titles, _) =
            get_or_fetch_wantlist(&console, None, &cfg, None, false, |_, _, _| Vec::new());
        assert!(titles.is_empty());
        assert!(is_recently_empty(dir.path(), "gba"));

        invalidate_cache(dir.path(), "gba");
        assert!(!is_recently_empty(dir.path(), "gba"));
    }

    #[test]
    fn mem_cache_lru_stays_bounded_at_64() {
        let dir = TempDir::new().unwrap();
        for i in 0..70 {
            let entry = CachedWantlist {
                console: format!("c{i}"),
                titles: vec![format!("Game {i}")],
                cached_at: Utc::now(),
                ttl_hours: DEFAULT_TTL_HOURS,
            };
            save_cached(dir.path(), &entry).unwrap();
        }
        let len = MEM_CACHE.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert!(len <= MEM_CACHE_MAX);
        // Clean up entries for this temp dir.
        invalidate_all(dir.path());
    }
}
