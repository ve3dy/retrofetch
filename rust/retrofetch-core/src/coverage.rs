//! Coverage computation across configured consoles and persisted state.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;

use crate::config::{ConfigError, ConsolesFile, is_supported_class, load_consoles};
use crate::state::{GameStatus, load_state};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleCoverage {
    pub shortname: String,
    pub class: String,
    pub target: usize,
    pub acquired: usize,
    pub unverified: usize,
    pub failed: usize,
    pub pending: usize,
    pub status: String,
    pub skipped_games: usize,
    pub cancelled: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageReport {
    pub by_console: Vec<ConsoleCoverage>,
    pub status_totals: BTreeMap<String, usize>,
    pub class_totals: BTreeMap<String, usize>,
    pub failed_games: Vec<(String, String, String)>,
    pub timestamp: String,
}

fn add_count(map: &mut BTreeMap<String, usize>, key: &str, delta: usize) {
    *map.entry(key.to_string()).or_insert(0) += delta;
}

pub fn compute_coverage(
    consoles_yml_path: &Path,
    roms_root: &Path,
) -> Result<CoverageReport, ConfigError> {
    let data = load_consoles(consoles_yml_path)?;
    Ok(compute_coverage_from_consoles(&data, roms_root))
}

/// Compute library coverage directly from an already-loaded [`ConsolesFile`].
pub fn compute_coverage_from_consoles(data: &ConsolesFile, roms_root: &Path) -> CoverageReport {
    let mut status_totals: BTreeMap<String, usize> = BTreeMap::new();
    let mut class_totals: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_console: Vec<ConsoleCoverage> = Vec::new();
    let mut failed_games: Vec<(String, String, String)> = Vec::new();

    for entry in &data.consoles {
        let shortname = if entry.shortname.is_empty() {
            "?".to_string()
        } else {
            entry.shortname.clone()
        };
        let class = if entry.class.is_empty() {
            "?".to_string()
        } else {
            entry.class.clone()
        };
        add_count(&mut class_totals, &class, 1);

        if !is_supported_class(&class) {
            let reason = entry
                .skip_reason
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("skipped");
            by_console.push(ConsoleCoverage {
                shortname,
                class,
                target: 0,
                acquired: 0,
                unverified: 0,
                failed: 0,
                pending: 0,
                status: format!("SKIPPED: {reason}"),
                skipped_games: 0,
                cancelled: 0,
            });
            add_count(&mut status_totals, "skipped", 1);
            continue;
        }

        let state = load_state(&shortname, roms_root);
        let mut acquired = 0usize;
        let mut unverified = 0usize;
        let mut failed = 0usize;
        let mut pending = 0usize;
        let mut skipped_games = 0usize;
        let mut cancelled = 0usize;

        for game in &state.games {
            match game.status {
                GameStatus::Acquired => acquired += 1,
                GameStatus::Unverified => unverified += 1,
                GameStatus::Failed => failed += 1,
                GameStatus::Pending => pending += 1,
                GameStatus::Skipped => skipped_games += 1,
                GameStatus::Cancelled => cancelled += 1,
            }
        }

        let target = state.games.len();
        add_count(&mut status_totals, "acquired", acquired);
        add_count(&mut status_totals, "unverified", unverified);
        add_count(&mut status_totals, "failed", failed);
        add_count(&mut status_totals, "pending", pending);
        if skipped_games > 0 {
            add_count(&mut status_totals, "skipped_games", skipped_games);
        }
        if cancelled > 0 {
            add_count(&mut status_totals, "cancelled", cancelled);
        }

        let status = if target == 0 {
            "not run".to_string()
        } else if acquired == target {
            "complete".to_string()
        } else {
            let mut parts = vec![format!("{acquired}/{target} acquired")];
            if failed > 0 {
                parts.push(format!("{failed} failed"));
            }
            if unverified > 0 {
                parts.push(format!("{unverified} unverified"));
            }
            if cancelled > 0 {
                parts.push(format!("{cancelled} cancelled"));
            }
            if skipped_games > 0 {
                parts.push(format!("{skipped_games} skipped"));
            }
            parts.join(", ")
        };

        for game in &state.games {
            if game.status == GameStatus::Failed {
                let reason = game
                    .attempts
                    .last()
                    .map(|a| a.result.as_str())
                    .unwrap_or("unknown");
                failed_games.push((shortname.clone(), game.title.clone(), reason.to_string()));
            }
        }

        by_console.push(ConsoleCoverage {
            shortname,
            class,
            target,
            acquired,
            unverified,
            failed,
            pending,
            status,
            skipped_games,
            cancelled,
        });
    }

    CoverageReport {
        by_console,
        status_totals,
        class_totals,
        failed_games,
        timestamp: Utc::now().to_rfc3339(),
    }
}

/// Return a `CoverageReport` filtered to a single console shortname.
pub fn filter_coverage_report(cov: &CoverageReport, console_name: &str) -> CoverageReport {
    let filtered_consoles: Vec<ConsoleCoverage> = cov
        .by_console
        .iter()
        .filter(|c| c.shortname == console_name)
        .cloned()
        .collect();
    let filtered_failed: Vec<(String, String, String)> = cov
        .failed_games
        .iter()
        .filter(|(short, _, _)| short == console_name)
        .cloned()
        .collect();

    let mut class_totals: BTreeMap<String, usize> = BTreeMap::new();
    let mut status_totals: BTreeMap<String, usize> = BTreeMap::new();
    for c in &filtered_consoles {
        add_count(&mut class_totals, &c.class, 1);
        if !is_supported_class(&c.class) {
            add_count(&mut status_totals, "skipped", 1);
        } else {
            add_count(&mut status_totals, "acquired", c.acquired);
            add_count(&mut status_totals, "unverified", c.unverified);
            add_count(&mut status_totals, "failed", c.failed);
            add_count(&mut status_totals, "pending", c.pending);
            if c.skipped_games > 0 {
                add_count(&mut status_totals, "skipped_games", c.skipped_games);
            }
            if c.cancelled > 0 {
                add_count(&mut status_totals, "cancelled", c.cancelled);
            }
        }
    }

    CoverageReport {
        by_console: filtered_consoles,
        status_totals,
        class_totals,
        failed_games: filtered_failed,
        timestamp: cov.timestamp.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn computes_and_filters_coverage() {
        let tmp = TempDir::new().unwrap();
        let consoles_yml = tmp.path().join("consoles.yml");
        fs::write(
            &consoles_yml,
            r#"consoles:
  - shortname: snes
    display_name: SNES
    class: A
    cd_based: false
    extensions: [.sfc]
  - shortname: amiga
    display_name: Amiga
    class: E
    cd_based: false
    extensions: []
    skip_reason: Home computer
"#,
        )
        .unwrap();

        let roms = tmp.path().join("roms");
        fs::create_dir_all(roms.join("snes")).unwrap();
        fs::write(
            roms.join("snes").join(".retrofetch-state.json"),
            r#"{
  "version": 2,
  "console": "snes",
  "last_run": null,
  "games": [
    {"title": "Game A", "status": "acquired", "attempts": []},
    {"title": "Game B", "status": "failed", "attempts": [{"source": "http", "result": "404", "ts": "2026-01-01T00:00:00Z"}]}
  ]
}"#,
        )
        .unwrap();

        let report = compute_coverage(&consoles_yml, &roms).unwrap();
        assert_eq!(report.by_console.len(), 2);
        assert_eq!(report.by_console[0].status, "1/2 acquired, 1 failed");
        assert_eq!(report.by_console[1].status, "SKIPPED: Home computer");
        assert_eq!(
            report.failed_games,
            vec![("snes".into(), "Game B".into(), "404".into())]
        );

        let filtered = filter_coverage_report(&report, "snes");
        assert_eq!(filtered.by_console.len(), 1);
        assert_eq!(filtered.class_totals.get("A"), Some(&1));
        assert_eq!(filtered.status_totals.get("failed"), Some(&1));
        assert!(!filtered.status_totals.contains_key("skipped"));
    }
}
