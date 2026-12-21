//! Async wantlist fetching across ranked catalog sources with disk/LRU cache integration.
//!
//! Connects `retrofetch_core::wantlist_cache` and `retrofetch_core::ranker` with live
//! `retrofetch_sources` adapters, matching `retrofetch/ranker.py::get_wantlist` and
//! `retrofetch/wantlist_cache.py::get_or_fetch_wantlist`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use chrono::Utc;
use futures_util::future::join_all;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{error, info, warn};

use retrofetch_core::config::{Config, ConsoleEntry, ConsoleOverride};
use retrofetch_core::ranker::project_wantlist_titles;
use retrofetch_core::wantlist_cache::{
    CachedWantlist, DEFAULT_TTL_HOURS, clear_empty_marker, load_cached, mark_empty, save_cached,
};

use crate::http::HttpClient;
use crate::registry::{
    SourceBuildOptions, has_minerva_paths, instantiate_source, is_authoritative_empty, source_spec,
    source_supports_console,
};
use crate::types::SourceAdapter;

type CacheKey = (PathBuf, String);

static ASYNC_FETCH_LOCKS: LazyLock<StdMutex<HashMap<CacheKey, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn async_lock_for(cache_dir: &std::path::Path, shortname: &str) -> Arc<AsyncMutex<()>> {
    let resolved = std::fs::canonicalize(cache_dir)
        .or_else(|_| std::path::absolute(cache_dir))
        .unwrap_or_else(|_| cache_dir.to_path_buf());
    let key = (resolved, shortname.to_owned());
    let mut map = ASYNC_FETCH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

fn append_unique(
    result: &mut Vec<String>,
    seen: &mut HashSet<String>,
    fetched: Vec<String>,
    limit: usize,
) -> bool {
    for title in fetched {
        let key = title.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        result.push(title);
        if limit > 0 && result.len() >= limit {
            return true;
        }
    }
    false
}

/// Fetch the raw ranked browse catalog for `console_entry` from configured ranking sources.
///
/// Include/exclude overrides are intentionally not applied here; pass the result through
/// `retrofetch_core::ranker::resolve_download_set` or `project_wantlist_titles`.
pub async fn fetch_wantlist(
    console_entry: &ConsoleEntry,
    overrides: Option<&ConsoleOverride>,
    config: &Config,
    limit: usize,
    http_client: Option<HttpClient>,
) -> Vec<String> {
    let source_order = match config.ranking_sources_by_class.get(&console_entry.class) {
        Some(list) if !list.is_empty() => list.as_slice(),
        _ => return Vec::new(),
    };

    let region_priority: Vec<String> = overrides
        .and_then(|o| o.region_priority.as_ref())
        .filter(|rp| !rp.is_empty())
        .cloned()
        .unwrap_or_else(|| config.region_priority.clone());

    let build_opts = SourceBuildOptions {
        allow_torrent: false,
        http_client,
        shared_telegram_feed: None,
        exclude_keywords: config.exclude_keywords.clone(),
    };

    let shortname = &console_entry.shortname;
    let aggregate = !has_minerva_paths(console_entry);
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::new();

    if aggregate && limit == 0 {
        let mut active: Vec<(String, Arc<dyn SourceAdapter>)> = Vec::new();
        for source_name in source_order {
            let Some(spec) = source_spec(source_name) else {
                warn!(
                    "ranker: unknown source {} for class {}",
                    source_name, console_entry.class
                );
                continue;
            };
            if !source_supports_console(spec, console_entry) {
                continue;
            }
            if let Some(source) = instantiate_source(source_name, console_entry, &build_opts) {
                active.push((source_name.clone(), source));
            }
        }

        let futs = active.into_iter().map(|(source_name, source)| {
            let rp = region_priority.clone();
            let short = shortname.clone();
            async move {
                match source.list_popular(0, &rp).await {
                    Ok(titles) => (source_name, Some(titles)),
                    Err(err) => {
                        error!(
                            "ranker: {} list_popular failed for {}: {}",
                            source_name, short, err.message
                        );
                        (source_name, None)
                    }
                }
            }
        });

        let batches = join_all(futs).await;
        for (source_name, maybe_titles) in batches {
            if let Some(titles) = maybe_titles
                && !titles.is_empty()
            {
                info!(
                    "ranker: {} supplied {} titles for {}",
                    source_name,
                    titles.len(),
                    shortname
                );
                append_unique(&mut result, &mut seen, titles, 0);
            }
        }
        return result;
    }

    for source_name in source_order {
        let Some(spec) = source_spec(source_name) else {
            warn!(
                "ranker: unknown source {} for class {}",
                source_name, console_entry.class
            );
            continue;
        };
        if !source_supports_console(spec, console_entry) {
            continue;
        }
        let Some(source) = instantiate_source(source_name, console_entry, &build_opts) else {
            continue;
        };
        let fetched = match source.list_popular(limit, &region_priority).await {
            Ok(titles) => titles,
            Err(err) => {
                error!(
                    "ranker: {} list_popular failed for {}: {}",
                    source_name, shortname, err.message
                );
                continue;
            }
        };
        if !fetched.is_empty() || is_authoritative_empty(source_name, console_entry) {
            info!(
                "ranker: {} supplied {} titles for {}",
                source_name,
                fetched.len(),
                shortname
            );
            if append_unique(&mut result, &mut seen, fetched, limit) || !aggregate {
                break;
            }
        }
    }

    result
}

/// Async counterpart of `retrofetch_core::wantlist_cache::get_or_fetch_wantlist`.
///
/// Returns `(projected_titles, from_cache)`.
pub async fn get_or_fetch_wantlist_async(
    console_entry: &ConsoleEntry,
    overrides: Option<&ConsoleOverride>,
    config: &Config,
    limit: Option<usize>,
    force_refresh: bool,
    http_client: Option<HttpClient>,
) -> (Vec<String>, bool) {
    let shortname = console_entry.shortname.as_str();
    let cache_dir = config.cache_dir.as_path();

    if !force_refresh && let Some(hit) = load_cached(cache_dir, shortname) {
        return (project_wantlist_titles(&hit.titles, overrides, limit), true);
    }

    let lock = async_lock_for(cache_dir, shortname);
    let _guard = lock.lock().await;

    if !force_refresh && let Some(hit) = load_cached(cache_dir, shortname) {
        return (project_wantlist_titles(&hit.titles, overrides, limit), true);
    }

    let ranking_override = overrides.and_then(|ov| {
        ov.region_priority.as_ref().map(|rp| ConsoleOverride {
            region_priority: Some(rp.clone()),
            ..Default::default()
        })
    });

    let raw_titles = fetch_wantlist(
        console_entry,
        ranking_override.as_ref(),
        config,
        0,
        http_client,
    )
    .await;

    let titles: Vec<String> = raw_titles
        .into_iter()
        .map(|t| html_escape::decode_html_entities(&t).into_owned())
        .collect();

    if !titles.is_empty() {
        clear_empty_marker(cache_dir, shortname);
        let entry = CachedWantlist {
            console: shortname.to_owned(),
            titles: titles.clone(),
            cached_at: Utc::now(),
            ttl_hours: DEFAULT_TTL_HOURS,
        };
        if let Err(err) = save_cached(cache_dir, &entry) {
            warn!("wantlist_cache: save failed for {shortname}: {err}");
        }
    } else {
        info!("wantlist_cache: empty result for {shortname} - recording short-lived marker");
        mark_empty(cache_dir, shortname);
    }

    (project_wantlist_titles(&titles, overrides, limit), false)
}
