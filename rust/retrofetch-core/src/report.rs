//! JSON and Markdown coverage report writers.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::ConfigError;
use crate::coverage::{CoverageReport, compute_coverage};
use crate::fs_util::atomic_write_text;

#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Serialize)]
struct ConsoleCoverageJson<'a> {
    shortname: &'a str,
    class: &'a str,
    target: usize,
    acquired: usize,
    unverified: usize,
    failed: usize,
    pending: usize,
    status: &'a str,
}

#[derive(Debug, Serialize)]
struct FailedGameJson<'a> {
    console: &'a str,
    title: &'a str,
    reason: &'a str,
}

#[derive(Debug, Serialize)]
struct CoverageReportJson<'a> {
    timestamp: &'a str,
    class_totals: &'a BTreeMap<String, usize>,
    status_totals: &'a BTreeMap<String, usize>,
    consoles: Vec<ConsoleCoverageJson<'a>>,
    failed_games: Vec<FailedGameJson<'a>>,
}

fn md_inline(value: &str) -> String {
    value
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .replace('\\', "\\\\")
        .replace('`', "\\`")
}

fn md_cell(value: &str) -> String {
    md_inline(value).replace('|', "\\|")
}

fn format_py_dict(map: &BTreeMap<String, usize>) -> String {
    let mut out = String::from("{");
    for (idx, (k, v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push('\'');
        out.push_str(&k.replace('\\', "\\\\").replace('\'', "\\'"));
        out.push_str("': ");
        out.push_str(&v.to_string());
    }
    out.push('}');
    out
}

fn to_json_payload(report: &CoverageReport) -> CoverageReportJson<'_> {
    CoverageReportJson {
        timestamp: &report.timestamp,
        class_totals: &report.class_totals,
        status_totals: &report.status_totals,
        consoles: report
            .by_console
            .iter()
            .map(|c| ConsoleCoverageJson {
                shortname: &c.shortname,
                class: &c.class,
                target: c.target,
                acquired: c.acquired,
                unverified: c.unverified,
                failed: c.failed,
                pending: c.pending,
                status: &c.status,
            })
            .collect(),
        failed_games: report
            .failed_games
            .iter()
            .map(|(short, title, reason)| FailedGameJson {
                console: short,
                title,
                reason,
            })
            .collect(),
    }
}

pub fn write_coverage_json(
    report: &CoverageReport,
    output_path: Option<&Path>,
) -> io::Result<String> {
    let payload = to_json_payload(report);
    let rendered = serde_json::to_string_pretty(&payload)
        .map_err(|e| io::Error::other(format!("JSON serialization failed: {e}")))?;
    if let Some(path) = output_path {
        atomic_write_text(path, &format!("{rendered}\n"), true)?;
    }
    Ok(rendered)
}

pub fn render_coverage_markdown(report: &CoverageReport) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("# retrofetch Coverage Report".to_string());
    lines.push(String::new());
    lines.push(format!("Generated: {}", report.timestamp));
    lines.push(String::new());
    lines.push("## Summary".to_string());
    lines.push(String::new());
    lines.push(format!(
        "- Classes: {}",
        format_py_dict(&report.class_totals)
    ));
    lines.push(format!(
        "- Game statuses: {}",
        format_py_dict(&report.status_totals)
    ));
    lines.push(String::new());
    lines.push("## Per-console".to_string());
    lines.push(String::new());
    lines.push(
        "| Console | Class | Target | Acquired | Unverified | Failed | Pending | Status |"
            .to_string(),
    );
    lines.push("|---|---|---|---|---|---|---|---|".to_string());
    for console in &report.by_console {
        lines.push(format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |",
            md_cell(&console.shortname),
            md_cell(&console.class),
            console.target,
            console.acquired,
            console.unverified,
            console.failed,
            console.pending,
            md_cell(&console.status),
        ));
    }
    lines.push(String::new());

    if !report.failed_games.is_empty() {
        lines.push("## Failed games".to_string());
        lines.push(String::new());
        for (shortname, title, reason) in &report.failed_games {
            lines.push(format!(
                "- {}: {} \u{2014} {}",
                md_inline(shortname),
                md_inline(title),
                md_inline(reason)
            ));
        }
        lines.push(String::new());
    }

    lines.join("\n")
}

pub fn write_coverage_markdown(report: &CoverageReport, output_path: &Path) -> io::Result<PathBuf> {
    let rendered = render_coverage_markdown(report);
    atomic_write_text(output_path, &rendered, true)?;
    Ok(output_path.to_path_buf())
}

pub fn generate_coverage_report(
    consoles_yml_path: &Path,
    roms_root: &Path,
    output_path: &Path,
) -> Result<PathBuf, ReportError> {
    let report = compute_coverage(consoles_yml_path, roms_root)?;
    let written = write_coverage_markdown(&report, output_path)?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage::ConsoleCoverage;
    use std::fs;
    use tempfile::TempDir;

    fn sample_report() -> CoverageReport {
        let mut class_totals = BTreeMap::new();
        class_totals.insert("A".to_string(), 1);
        let mut status_totals = BTreeMap::new();
        status_totals.insert("acquired".to_string(), 1);
        status_totals.insert("failed".to_string(), 1);
        status_totals.insert("pending".to_string(), 0);
        status_totals.insert("unverified".to_string(), 0);
        CoverageReport {
            by_console: vec![ConsoleCoverage {
                shortname: "snes".to_string(),
                class: "A".to_string(),
                target: 2,
                acquired: 1,
                unverified: 0,
                failed: 1,
                pending: 0,
                status: "1/2 acquired, 1 failed | check `log`".to_string(),
                skipped_games: 0,
                cancelled: 0,
            }],
            status_totals,
            class_totals,
            failed_games: vec![(
                "snes".to_string(),
                "Game `A`\nLine2".to_string(),
                "timeout\\retry".to_string(),
            )],
            timestamp: "2026-12-21T00:00:00+00:00".to_string(),
        }
    }

    #[test]
    fn writes_exact_json_and_markdown() {
        let tmp = TempDir::new().unwrap();
        let report = sample_report();

        let json_path = tmp.path().join("coverage.json");
        let rendered_json = write_coverage_json(&report, Some(&json_path)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered_json).unwrap();
        assert_eq!(parsed["timestamp"], "2026-12-21T00:00:00+00:00");
        assert_eq!(parsed["class_totals"]["A"], 1);
        assert_eq!(parsed["consoles"][0]["shortname"], "snes");
        assert_eq!(parsed["failed_games"][0]["console"], "snes");
        assert_eq!(
            fs::read_to_string(&json_path).unwrap(),
            format!("{rendered_json}\n")
        );

        let md_path = tmp.path().join("coverage.md");
        write_coverage_markdown(&report, &md_path).unwrap();
        let md = fs::read_to_string(&md_path).unwrap();
        assert!(md.contains("# retrofetch Coverage Report\n"));
        assert!(md.contains("- Classes: {'A': 1}\n"));
        assert!(md.contains(
            "| snes | A | 2 | 1 | 0 | 1 | 0 | 1/2 acquired, 1 failed \\| check \\`log\\` |"
        ));
        assert!(md.contains("- snes: Game \\`A\\` Line2 \u{2014} timeout\\\\retry\n"));
    }
}
