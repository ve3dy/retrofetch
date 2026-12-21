//! No-Intro / Redump filename parsing, 1G1R grouping, and catalog construction.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Schema version for wantlist / catalog caches.
pub const CATALOG_SCHEMA_VERSION: u32 = 5;

/// A single downloadable file entry inside a catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFile {
    pub filename: String,
    pub url: String,
    pub size: Option<u64>,
}

/// Parsed No-Intro / Redump filename metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedName {
    pub title: String,
    pub regions: Vec<String>,
    pub revision: Option<String>,
    pub disc: Option<u32>,
    pub tags: Vec<String>,
    pub is_unlicensed_variant: bool,
}

/// A grouped catalog entry (single-disc or multi-disc release).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub title: String,
    pub region: String,
    pub files: Vec<CatalogFile>,
    pub source: String,
    pub tags: Vec<String>,
}

static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*(\(([^()]*)\)|\[([^\[\]]*)\])").expect("valid TOKEN_RE"));
static REV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:rev(?:ision)?\s*)?([0-9]+[A-Za-z]?)$").expect("valid REV_RE")
});
static REV_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^rev(?:ision)?\s+(.+)$").expect("valid REV_PREFIX_RE"));
static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^v(?:er(?:sion)?\.?\s*)?([0-9]+(?:\.[0-9]+)*)$").expect("valid VERSION_RE")
});
static DISC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:disc|disk)\s*([0-9]+)").expect("valid DISC_RE"));
static DISC_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*\((?:Disc|Disk)\s*\d+[^)]*\)").expect("valid DISC_PATTERN")
});
static NON_ALNUM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^0-9a-z]+").expect("valid NON_ALNUM_RE"));
static REV_PART_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\d+|[a-z]+").expect("valid REV_PART_RE"));
static UNLICENSED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:aftermarket|beta|demo|hack|homebrew|kiosk|pirate|proto|prototype|sample|trade\s+demo|unl|unlicensed)\b",
    )
    .expect("valid UNLICENSED_RE")
});

const ARTICLES: &[&str] = &["the", "a", "an"];
const BIOS_MARKERS: &[&str] = &["[bios]", "(bios)", " bios "];

/// Exact 29 No-Intro/Redump region aliases matching Python's `_REGION_ALIASES`.
static REGION_ALIASES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "Argentina",
        "Asia",
        "Australia",
        "Brazil",
        "Canada",
        "China",
        "Denmark",
        "Europe",
        "Finland",
        "France",
        "Germany",
        "Greece",
        "Hong Kong",
        "Italy",
        "Japan",
        "Korea",
        "Netherlands",
        "Norway",
        "Poland",
        "Portugal",
        "Russia",
        "Spain",
        "Sweden",
        "Taiwan",
        "UK",
        "USA",
        "United Kingdom",
        "Unknown",
        "World",
    ]
    .into_iter()
    .collect()
});

static REGION_ALIASES_FOLDED: LazyLock<HashMap<&'static str, String>> = LazyLock::new(|| {
    REGION_ALIASES
        .iter()
        .map(|&r| (r, r.to_lowercase()))
        .collect()
});

/// Strip any `(Disc N ...)` / `(Disk N ...)` marker from a title.
pub fn strip_disc_marker(title: &str) -> String {
    DISC_PATTERN.replace_all(title, "").trim().to_owned()
}

fn stem(filename: &str) -> &str {
    let slash = filename
        .rfind('/')
        .into_iter()
        .chain(filename.rfind('\\'))
        .max();
    let name = match slash {
        Some(idx) => &filename[idx + 1..],
        None => filename,
    };
    if let Some(dot) = name.rfind('.')
        && dot > 0
    {
        return &name[..dot];
    }
    name
}

fn revision_from_token(token: &str) -> Option<String> {
    if let Some(caps) = REV_PREFIX_RE.captures(token) {
        return Some(caps[1].trim().to_owned());
    }
    if let Some(caps) = VERSION_RE.captures(token) {
        return Some(format!("v{}", &caps[1]));
    }
    if token.to_ascii_lowercase().starts_with("rev")
        && let Some(caps) = REV_RE.captures(token)
    {
        return Some(caps[1].trim().to_owned());
    }
    None
}

fn is_unlicensed(tags: &[String]) -> bool {
    tags.iter().any(|tag| UNLICENSED_RE.is_match(tag))
}

/// Parse the common No-Intro/Redump filename token convention.
pub fn parse_nointro_name(filename: &str) -> ParsedName {
    let name = stem(filename).trim();
    let mut title_end: Option<usize> = None;
    let mut regions: Vec<String> = Vec::new();
    let mut revision: Option<String> = None;
    let mut disc: Option<u32> = None;
    let mut tags: Vec<String> = Vec::new();

    for caps in TOKEN_RE.captures_iter(name) {
        if title_end.is_none()
            && let Some(m) = caps.get(0)
        {
            title_end = Some(m.start());
        }
        let token = caps
            .get(2)
            .or_else(|| caps.get(3))
            .map(|m| m.as_str().trim())
            .unwrap_or("");
        if token.is_empty() {
            continue;
        }
        let parts: Vec<&str> = token.split(',').map(str::trim).collect();
        if !parts.is_empty() && parts.iter().all(|part| REGION_ALIASES.contains(part)) {
            regions.extend(parts.into_iter().map(str::to_owned));
            continue;
        }
        if let Some(rev) = revision_from_token(token) {
            revision = Some(rev);
            continue;
        }
        if let Some(disc_caps) = DISC_RE.captures(token)
            && let Ok(num) = disc_caps[1].parse::<u32>()
        {
            disc = Some(num);
            continue;
        }
        tags.push(token.to_owned());
    }

    let title = match title_end {
        Some(end) => name[..end].trim().to_owned(),
        None => name.to_owned(),
    };
    let is_unlicensed_variant = is_unlicensed(&tags);
    ParsedName {
        title,
        regions,
        revision,
        disc,
        tags,
        is_unlicensed_variant,
    }
}

/// Normalize a game title for 1G1R grouping and fuzzy lookup.
pub fn normalize_title(title: &str) -> String {
    let mut value = title.to_lowercase().trim().to_owned();
    for article in ARTICLES {
        let suffix = format!(", {article}");
        if let Some(stripped) = value.strip_suffix(&suffix) {
            value = stripped.to_owned();
            break;
        }
    }
    for article in ARTICLES {
        let prefix = format!("{article} ");
        if let Some(stripped) = value.strip_prefix(&prefix) {
            value = stripped.to_owned();
            break;
        }
    }
    NON_ALNUM_RE.replace_all(&value, " ").trim().to_owned()
}

/// Alias for [`normalize_title`] used as a canonical grouping key.
pub fn title_key(title: &str) -> String {
    normalize_title(title)
}

fn region_rank(
    regions: &[String],
    priority_len: usize,
    priority_index: &HashMap<String, usize>,
) -> (usize, String) {
    if regions.is_empty() {
        return (priority_len, "Unknown".to_owned());
    }
    let mut best_rank = priority_len;
    let mut best_region = regions[0].clone();
    for region in regions {
        let folded = REGION_ALIASES_FOLDED
            .get(region.as_str())
            .cloned()
            .unwrap_or_else(|| region.to_lowercase());
        if let Some(&rank) = priority_index.get(&folded)
            && rank < best_rank
        {
            best_rank = rank;
            best_region = region.clone();
            if best_rank == 0 {
                break;
            }
        }
    }
    (best_rank, best_region)
}

/// Compute a comparable numeric tuple score for a revision string (`Rev A`, `v1.2`, `Rev 1`, etc.).
pub fn revision_score(revision: Option<&str>) -> Vec<u32> {
    let Some(rev) = revision else {
        return vec![0];
    };
    let mut text = rev.trim();
    if text.is_empty() {
        return vec![0];
    }
    let bytes = text.as_bytes();
    if bytes.len() > 1 && (bytes[0] == b'v' || bytes[0] == b'V') && bytes[1].is_ascii_digit() {
        text = &text[1..];
    }

    let mut parts: Vec<u32> = Vec::new();
    for m in REV_PART_RE.find_iter(text) {
        let tok = m.as_str();
        if tok.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = tok.parse::<u32>() {
                parts.push(n);
            }
        } else {
            let mut value: u32 = 0;
            for b in tok.bytes() {
                let lower = b.to_ascii_lowercase();
                if lower.is_ascii_lowercase() {
                    value = value
                        .saturating_mul(26)
                        .saturating_add(u32::from(lower - b'a' + 1));
                }
            }
            if value > 0 {
                parts.push(value);
            }
        }
    }
    if parts.is_empty() { vec![0] } else { parts }
}

/// Return `true` if a file should be excluded based on BIOS markers, unlicensed tags, or keywords.
pub fn should_exclude(filename: &str, parsed: &ParsedName, exclude_keywords: &[String]) -> bool {
    let filename_cf = filename.to_lowercase();
    let lowered = format!(" {filename_cf} ");
    for marker in BIOS_MARKERS {
        if lowered.contains(marker) {
            return true;
        }
    }
    if parsed.is_unlicensed_variant {
        return true;
    }
    for kw in exclude_keywords {
        if !kw.is_empty() && filename_cf.contains(&kw.to_lowercase()) {
            return true;
        }
    }
    false
}

fn dedup_tags(tags: &[String]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for tag in tags {
        if seen.insert(tag.as_str()) {
            out.push(tag.clone());
        }
    }
    out
}

fn entry_for_file(
    catalog_file: CatalogFile,
    parsed: ParsedName,
    priority_len: usize,
    priority_index: &HashMap<String, usize>,
) -> CatalogEntry {
    let (_rank, region) = region_rank(&parsed.regions, priority_len, priority_index);
    CatalogEntry {
        title: parsed.title,
        region,
        files: vec![catalog_file],
        source: "catalog".to_owned(),
        tags: dedup_tags(&parsed.tags),
    }
}

/// Group parsed files by normalized title and apply 1G1R selection (region -> revision -> tags/discs).
pub fn group_and_select(
    parsed_files: Vec<(CatalogFile, ParsedName)>,
    region_priority: &[String],
    one_g_one_r: bool,
) -> Vec<CatalogEntry> {
    let priority_index: HashMap<String, usize> = region_priority
        .iter()
        .enumerate()
        .map(|(i, r)| (r.to_lowercase(), i))
        .collect();
    let priority_len = region_priority.len();

    if !one_g_one_r {
        return parsed_files
            .into_iter()
            .map(|(cf, parsed)| entry_for_file(cf, parsed, priority_len, &priority_index))
            .collect();
    }

    let mut grouped: IndexMap<String, Vec<(CatalogFile, ParsedName)>> = IndexMap::new();
    for (cf, parsed) in parsed_files {
        grouped
            .entry(normalize_title(&parsed.title))
            .or_default()
            .push((cf, parsed));
    }

    let mut entries: Vec<CatalogEntry> = Vec::with_capacity(grouped.len());
    for (_key, group) in grouped {
        if group.len() == 1 {
            let (cf, parsed) = group.into_iter().next().expect("non-empty group");
            entries.push(entry_for_file(cf, parsed, priority_len, &priority_index));
            continue;
        }

        let ranked: Vec<((usize, String), CatalogFile, ParsedName)> = group
            .into_iter()
            .map(|(cf, parsed)| {
                let rr = region_rank(&parsed.regions, priority_len, &priority_index);
                (rr, cf, parsed)
            })
            .collect();

        let best_region_rank = ranked
            .iter()
            .map(|((rank, _), _, _)| *rank)
            .min()
            .unwrap_or(priority_len);

        let region_candidates: Vec<(Vec<u32>, String, CatalogFile, ParsedName)> = ranked
            .into_iter()
            .filter(|((rank, _), _, _)| *rank == best_region_rank)
            .map(|((_, region), cf, parsed)| {
                let score = revision_score(parsed.revision.as_deref());
                (score, region, cf, parsed)
            })
            .collect();

        let best_revision = region_candidates
            .iter()
            .map(|(score, _, _, _)| score)
            .max()
            .cloned()
            .unwrap_or_else(|| vec![0]);

        let mut release: Vec<(String, CatalogFile, ParsedName)> = region_candidates
            .into_iter()
            .filter(|(score, _, _, _)| *score == best_revision)
            .map(|(_, region, cf, parsed)| (region, cf, parsed))
            .collect();

        let has_discs = release.iter().any(|(_, _, p)| p.disc.is_some());
        if has_discs {
            release.retain(|(_, _, p)| p.disc.is_some());
        } else if let Some(best) = release.into_iter().min_by(|a, b| {
            let ka = (!a.2.tags.is_empty(), a.2.tags.len(), a.1.filename.as_str());
            let kb = (!b.2.tags.is_empty(), b.2.tags.len(), b.1.filename.as_str());
            ka.cmp(&kb)
        }) {
            release = vec![best];
        } else {
            release = Vec::new();
        }

        release.sort_by(|a, b| {
            let ka = (
                a.2.disc.is_none(),
                a.2.disc.unwrap_or(0),
                a.1.filename.as_str(),
            );
            let kb = (
                b.2.disc.is_none(),
                b.2.disc.unwrap_or(0),
                b.1.filename.as_str(),
            );
            ka.cmp(&kb)
        });

        if release.is_empty() {
            continue;
        }
        let region = release[0].0.clone();
        let title = release[0].2.title.clone();
        let mut tags: Vec<String> = Vec::new();
        let mut files: Vec<CatalogFile> = Vec::with_capacity(release.len());
        for (_r, cf, parsed) in release {
            for tag in parsed.tags {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            files.push(cf);
        }

        entries.push(CatalogEntry {
            title,
            region,
            files,
            source: "catalog".to_owned(),
            tags,
        });
    }

    entries.sort_by_key(|a| a.title.to_lowercase());
    entries
}

/// Filter, parse, and group raw catalog files into deduplicated [`CatalogEntry`] items.
pub fn build_catalog(
    files: &[CatalogFile],
    region_priority: &[String],
    exclude_keywords: &[String],
    one_g_one_r: bool,
) -> Vec<CatalogEntry> {
    let mut parsed_files: Vec<(CatalogFile, ParsedName)> = Vec::new();
    for cf in files {
        let parsed = parse_nointro_name(&cf.filename);
        if parsed.title.is_empty() {
            continue;
        }
        if should_exclude(&cf.filename, &parsed, exclude_keywords) {
            continue;
        }
        parsed_files.push((cf.clone(), parsed));
    }
    group_and_select(parsed_files, region_priority, one_g_one_r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf(name: &str) -> CatalogFile {
        CatalogFile {
            filename: name.into(),
            url: format!("https://example.test/{name}"),
            size: Some(1024),
        }
    }

    #[test]
    fn parses_nointro_regions_revisions_discs_and_tags() {
        let p = parse_nointro_name("Final Fantasy VII (USA, Europe) (Rev 1) (Disc 2) (En,Fr).chd");
        assert_eq!(p.title, "Final Fantasy VII");
        assert_eq!(p.regions, vec!["USA", "Europe"]);
        assert_eq!(p.revision.as_deref(), Some("1"));
        assert_eq!(p.disc, Some(2));
        assert_eq!(p.tags, vec!["En,Fr"]);
        assert!(!p.is_unlicensed_variant);

        let beta = parse_nointro_name("Star Fox 2 (USA) (Proto).sfc");
        assert!(beta.is_unlicensed_variant);
    }

    #[test]
    fn normalize_title_strips_articles_and_punctuation() {
        assert_eq!(normalize_title("Legend of Zelda, The"), "legend of zelda");
        assert_eq!(normalize_title("The Legend of Zelda"), "legend of zelda");
        assert_eq!(normalize_title("A Link to the Past!"), "link to the past");
        assert_eq!(
            strip_disc_marker("Metal Gear Solid (Disc 1)"),
            "Metal Gear Solid"
        );
    }

    #[test]
    fn revision_score_orders_numeric_and_alpha_revisions() {
        assert_eq!(revision_score(None), vec![0]);
        assert_eq!(revision_score(Some("A")), vec![1]);
        assert_eq!(revision_score(Some("B")), vec![2]);
        assert_eq!(revision_score(Some("AA")), vec![27]);
        assert_eq!(revision_score(Some("v1.2")), vec![1, 2]);
        assert!(revision_score(Some("v1.10")) > revision_score(Some("v1.2")));
    }

    #[test]
    fn build_catalog_applies_1g1r_region_revision_and_multidisc() {
        let files = vec![
            cf("Chrono Trigger (Japan).sfc"),
            cf("Chrono Trigger (USA).sfc"),
            cf("Chrono Trigger (USA) (Rev 1).sfc"),
            cf("Chrono Trigger (USA) (Beta).sfc"),
            cf("[BIOS] Nintendo (USA).bin"),
            cf("Final Fantasy VII (USA) (Disc 2).chd"),
            cf("Final Fantasy VII (USA) (Disc 1).chd"),
        ];
        let priority = vec!["USA".into(), "Europe".into(), "Japan".into()];
        let exclude = vec!["(Beta)".into()];

        let entries = build_catalog(&files, &priority, &exclude, true);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "Chrono Trigger");
        assert_eq!(entries[0].files.len(), 1);
        assert_eq!(
            entries[0].files[0].filename,
            "Chrono Trigger (USA) (Rev 1).sfc"
        );

        assert_eq!(entries[1].title, "Final Fantasy VII");
        assert_eq!(entries[1].files.len(), 2);
        assert_eq!(
            entries[1].files[0].filename,
            "Final Fantasy VII (USA) (Disc 1).chd"
        );
        assert_eq!(
            entries[1].files[1].filename,
            "Final Fantasy VII (USA) (Disc 2).chd"
        );
    }

    #[test]
    fn region_aliases_has_exact_29_entries() {
        assert_eq!(REGION_ALIASES.len(), 29);
    }
}
