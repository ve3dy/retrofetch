//! Ranked download-set resolution, batch merging, and deduplication.

use std::collections::HashSet;

use tracing::warn;

use crate::config::ConsoleOverride;

/// Merge multiple ranked title batches in order, deduplicating case-insensitively.
///
/// If `limit > 0`, stops once `limit` unique titles have been collected.
pub fn merge_ranked_batches(batches: &[Vec<String>], limit: usize) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::new();
    for batch in batches {
        for title in batch {
            let key = title.to_lowercase();
            if !seen.insert(key) {
                continue;
            }
            result.push(title.clone());
            if limit > 0 && result.len() >= limit {
                return result;
            }
        }
    }
    result
}

/// Apply per-console `exclude` overrides and an optional `limit` to a raw browse list.
pub fn project_wantlist_titles(
    titles: &[String],
    overrides: Option<&ConsoleOverride>,
    limit: Option<usize>,
) -> Vec<String> {
    let excluded: HashSet<String> = overrides
        .map(|ov| ov.exclude.iter().map(|t| t.to_lowercase()).collect())
        .unwrap_or_default();

    let mut filtered: Vec<String> = titles
        .iter()
        .filter(|t| !excluded.contains(&t.to_lowercase()))
        .cloned()
        .collect();

    if let Some(lim) = limit
        && lim > 0
        && filtered.len() > lim
    {
        filtered.truncate(lim);
    }
    filtered
}

/// Resolve the actual download queue from a raw catalog and optional per-console overrides.
///
/// If `override_cfg.include` is non-empty, the queue is **exact** `include` minus `exclude`
/// preserving `include` order (and deduplicating case-insensitively). Missing `include` titles
/// are retained with a warning so user-authored overrides can still be attempted by exact lookup.
/// Otherwise, returns `titles` minus `exclude` deduplicated and capped at `limit` (if `limit > 0`).
pub fn resolve_download_set(
    titles: &[String],
    override_cfg: Option<&ConsoleOverride>,
    limit: usize,
) -> Vec<String> {
    let include: &[String] = override_cfg.map(|o| o.include.as_slice()).unwrap_or(&[]);
    let exclude: HashSet<String> = override_cfg
        .map(|o| o.exclude.iter().map(|t| t.to_lowercase()).collect())
        .unwrap_or_default();
    let catalog_keys: HashSet<String> = titles.iter().map(|t| t.to_lowercase()).collect();

    if !include.is_empty() {
        let mut result: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for title in include {
            let key = title.to_lowercase();
            if seen.contains(&key) || exclude.contains(&key) {
                continue;
            }
            seen.insert(key.clone());
            if !catalog_keys.contains(&key) {
                warn!("ranker: included title not found in catalog: {title}");
            }
            result.push(title.clone());
        }
        return result;
    }

    let mut result: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for title in titles {
        let key = title.to_lowercase();
        if seen.contains(&key) || exclude.contains(&key) {
            continue;
        }
        seen.insert(key);
        result.push(title.clone());
        if limit > 0 && result.len() >= limit {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_download_set_respects_include_as_exact_set() {
        let titles = vec![
            "Super Mario Bros.".into(),
            "Contra".into(),
            "Metroid".into(),
        ];
        let ov = ConsoleOverride {
            include: vec![
                "Metroid".into(),
                "Custom Title".into(),
                "metroid".into(),
                "Contra".into(),
            ],
            exclude: vec!["contra".into()],
            limit: None,
            region_priority: None,
        };
        let resolved = resolve_download_set(&titles, Some(&ov), 1);
        assert_eq!(resolved, vec!["Metroid", "Custom Title"]);
    }

    #[test]
    fn resolve_download_set_dedups_excludes_and_caps_limit() {
        let titles = vec![
            "Mario".into(),
            "mario".into(),
            "Zelda".into(),
            "Metroid".into(),
            "Castlevania".into(),
        ];
        let ov = ConsoleOverride {
            exclude: vec!["zelda".into()],
            ..Default::default()
        };
        let resolved = resolve_download_set(&titles, Some(&ov), 2);
        assert_eq!(resolved, vec!["Mario", "Metroid"]);
    }

    #[test]
    fn merge_ranked_batches_deduplicates_preserving_first_casing() {
        let batches = vec![
            vec!["Chrono Trigger".into(), "EarthBound".into()],
            vec!["chrono trigger".into(), "Super Metroid".into()],
        ];
        assert_eq!(
            merge_ranked_batches(&batches, 0),
            vec!["Chrono Trigger", "EarthBound", "Super Metroid"]
        );
        assert_eq!(
            merge_ranked_batches(&batches, 2),
            vec!["Chrono Trigger", "EarthBound"]
        );
    }
}
