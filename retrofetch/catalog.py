from __future__ import annotations

import re
from dataclasses import dataclass

CATALOG_SCHEMA_VERSION = 5


@dataclass(frozen=True)
class CatalogFile:
    filename: str
    url: str
    size: int | None


@dataclass
class ParsedName:
    title: str
    regions: list[str]
    revision: str | None
    disc: int | None
    tags: list[str]
    is_unlicensed_variant: bool


@dataclass
class CatalogEntry:
    title: str
    region: str
    files: list[CatalogFile]
    source: str
    tags: list[str]


_TOKEN_RE = re.compile(r"\s*(\(([^()]*)\)|\[([^\[\]]*)\])")
_REV_RE = re.compile(r"^(?:rev(?:ision)?\s*)?([0-9]+[A-Za-z]?)$", re.IGNORECASE)
_REV_PREFIX_RE = re.compile(r"^rev(?:ision)?\s+(.+)$", re.IGNORECASE)
_VERSION_RE = re.compile(r"^v(?:er(?:sion)?\.?\s*)?([0-9]+(?:\.[0-9]+)*)$", re.IGNORECASE)
_DISC_RE = re.compile(r"^(?:disc|disk)\s*([0-9]+)", re.IGNORECASE)
_DISC_PATTERN = re.compile(r"\s*\((?:Disc|Disk)\s*\d+[^)]*\)", re.IGNORECASE)
_NON_ALNUM_RE = re.compile(r"[^0-9a-z]+")
_REV_PART_RE = re.compile(r"\d+|[a-z]+", re.IGNORECASE)
_ARTICLES = ("the", "a", "an")
_UNLICENSED_MARKERS = (
    "aftermarket",
    "beta",
    "demo",
    "hack",
    "homebrew",
    "kiosk",
    "pirate",
    "proto",
    "prototype",
    "sample",
    "trade demo",
    "unl",
    "unlicensed",
)
_UNLICENSED_RE = re.compile(
    r"\b(?:"
    + "|".join(
        re.escape(marker).replace(r"\ ", r"\s+") for marker in _UNLICENSED_MARKERS
    )
    + r")\b",
    re.IGNORECASE,
)
_BIOS_MARKERS = ("[bios]", "(bios)", " bios ")

_REGION_ALIASES = {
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
}
_REGION_ALIASES_FOLDED: dict[str, str] = {
    region: region.casefold() for region in _REGION_ALIASES
}


def strip_disc_marker(title: str) -> str:
    return _DISC_PATTERN.sub("", title).strip()


def _stem(filename: str) -> str:
    slash = max(filename.rfind("/"), filename.rfind("\\"))
    name = filename[slash + 1 :] if slash != -1 else filename
    dot = name.rfind(".")
    if dot > 0:
        return name[:dot]
    return name


def _revision_from_token(token: str) -> str | None:
    prefixed = _REV_PREFIX_RE.match(token)
    if prefixed:
        return prefixed.group(1).strip()
    versioned = _VERSION_RE.match(token)
    if versioned:
        return "v" + versioned.group(1)
    rev = _REV_RE.match(token)
    if rev and token.lower().startswith("rev"):
        return rev.group(1).strip()
    return None


def _is_unlicensed(tags: list[str]) -> bool:
    return any(_UNLICENSED_RE.search(tag) is not None for tag in tags)


def parse_nointro_name(filename: str) -> ParsedName:
    """Parse the common No-Intro/Redump filename token convention."""

    name = _stem(filename).strip()
    title_end: int | None = None
    regions: list[str] = []
    revision: str | None = None
    disc: int | None = None
    tags: list[str] = []

    for match in _TOKEN_RE.finditer(name):
        if title_end is None:
            title_end = match.start()
        token = (
            match.group(2) if match.group(2) is not None else match.group(3) or ""
        ).strip()
        if not token:
            continue
        parts = [part.strip() for part in token.split(",")]
        if parts and all(part in _REGION_ALIASES for part in parts):
            regions.extend(parts)
            continue
        rev = _revision_from_token(token)
        if rev is not None:
            revision = rev
            continue
        disc_match = _DISC_RE.match(token)
        if disc_match:
            disc = int(disc_match.group(1))
            continue
        tags.append(token)

    title = name[:title_end].strip() if title_end is not None else name
    return ParsedName(
        title=title,
        regions=regions,
        revision=revision,
        disc=disc,
        tags=tags,
        is_unlicensed_variant=_is_unlicensed(tags),
    )


def _normalize_title(title: str) -> str:
    value = title.casefold().strip()
    for article in _ARTICLES:
        suffix = f", {article}"
        if value.endswith(suffix):
            value = value[: -len(suffix)]
            break
    for article in _ARTICLES:
        prefix = f"{article} "
        if value.startswith(prefix):
            value = value[len(prefix) :]
            break
    return _NON_ALNUM_RE.sub(" ", value).strip()


def _region_rank(
    regions: list[str],
    priority: list[str],
    priority_index: dict[str, int] | None = None,
) -> tuple[int, str]:
    if not regions:
        return (len(priority), "Unknown")
    if priority_index is None:
        priority_index = {region.casefold(): i for i, region in enumerate(priority)}
    best_rank = len(priority)
    best_region = regions[0]
    for region in regions:
        folded = _REGION_ALIASES_FOLDED.get(region)
        if folded is None:
            folded = region.casefold()
        rank = priority_index.get(folded)
        if rank is not None and rank < best_rank:
            best_rank = rank
            best_region = region
            if best_rank == 0:
                break
    return (best_rank, best_region)


def _revision_score(revision: str | None) -> tuple[int, ...]:
    if not revision:
        return (0,)
    text = revision.strip()
    if text.lower().startswith("v") and len(text) > 1 and text[1].isdigit():
        text = text[1:]
    parts: list[int] = []
    for token in _REV_PART_RE.findall(text):
        if token.isdigit():
            parts.append(int(token))
        else:
            # Map alphabetic revisions (Rev A=1, Rev B=2, ..., Rev AA=27).
            value = 0
            for ch in token.lower():
                if "a" <= ch <= "z":
                    value = value * 26 + (ord(ch) - ord("a") + 1)
            if value:
                parts.append(value)
    return tuple(parts) if parts else (0,)


def _should_exclude(
    filename: str, parsed: ParsedName, exclude_keywords_cf: tuple[str, ...]
) -> bool:
    filename_cf = filename.casefold()
    lowered = f" {filename_cf} "
    for marker in _BIOS_MARKERS:
        if marker in lowered:
            return True
    if parsed.is_unlicensed_variant:
        return True
    for keyword in exclude_keywords_cf:
        if keyword in filename_cf:
            return True
    return False


def _entry_for_file(
    catalog_file: CatalogFile,
    parsed: ParsedName,
    region_priority: list[str],
    priority_index: dict[str, int],
) -> CatalogEntry:
    _rank, region = _region_rank(parsed.regions, region_priority, priority_index)
    return CatalogEntry(
        title=parsed.title,
        region=region,
        files=[catalog_file],
        source="catalog",
        tags=list(dict.fromkeys(parsed.tags)),
    )


def build_catalog(
    files: list[CatalogFile],
    *,
    region_priority: list[str],
    exclude_keywords: list[str],
    one_g_one_r: bool = True,
) -> list[CatalogEntry]:
    exclude_keywords_cf = tuple(kw.casefold() for kw in exclude_keywords if kw)
    priority_index = {region.casefold(): i for i, region in enumerate(region_priority)}
    parsed_files: list[tuple[CatalogFile, ParsedName]] = []
    for catalog_file in files:
        parsed = parse_nointro_name(catalog_file.filename)
        if not parsed.title:
            continue
        if _should_exclude(catalog_file.filename, parsed, exclude_keywords_cf):
            continue
        parsed_files.append((catalog_file, parsed))

    if not one_g_one_r:
        return [
            _entry_for_file(catalog_file, parsed, region_priority, priority_index)
            for catalog_file, parsed in parsed_files
        ]

    grouped: dict[str, list[tuple[CatalogFile, ParsedName]]] = {}
    for catalog_file, parsed in parsed_files:
        grouped.setdefault(_normalize_title(parsed.title), []).append((catalog_file, parsed))

    entries: list[CatalogEntry] = []
    for group in grouped.values():
        if len(group) == 1:
            catalog_file, parsed = group[0]
            entries.append(
                _entry_for_file(catalog_file, parsed, region_priority, priority_index)
            )
            continue
        ranked = [
            (
                _region_rank(parsed.regions, region_priority, priority_index),
                catalog_file,
                parsed,
            )
            for catalog_file, parsed in group
        ]
        best_region_rank = min(item[0][0] for item in ranked)
        region_candidates = [
            (_revision_score(parsed.revision), region, catalog_file, parsed)
            for (rank, region), catalog_file, parsed in ranked
            if rank == best_region_rank
        ]
        best_revision = max(item[0] for item in region_candidates)
        release = [
            (region, catalog_file, parsed)
            for rev_score, region, catalog_file, parsed in region_candidates
            if rev_score == best_revision
        ]
        disc_release = [item for item in release if item[2].disc is not None]
        if disc_release:
            release = disc_release
        else:
            release = [
                min(
                    release,
                    key=lambda item: (
                        bool(item[2].tags),
                        len(item[2].tags),
                        item[1].filename,
                    ),
                )
            ]
        release.sort(key=lambda item: (item[2].disc is None, item[2].disc or 0, item[1].filename))
        region, _display_file, display_parsed = release[0]
        tags: list[str] = []
        for _region, _file, parsed in release:
            for tag in parsed.tags:
                if tag not in tags:
                    tags.append(tag)
        entries.append(
            CatalogEntry(
                title=display_parsed.title,
                region=region,
                files=[catalog_file for _region, catalog_file, _parsed in release],
                source="catalog",
                tags=tags,
            )
        )

    entries.sort(key=lambda entry: entry.title.casefold())
    return entries
