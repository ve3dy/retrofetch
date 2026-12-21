"""Centralized source adapter metadata, discovery, and instantiation."""

from __future__ import annotations

import importlib
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, cast

from retrofetch.config import is_supported_class
from retrofetch.sources import SourceAdapter

SourceFactory = tuple[str, str] | Callable[..., Any]


@dataclass(frozen=True)
class SourceSpec:
    name: str
    module: str
    cls_name: str
    slug_field: str | None = None
    consoles: tuple[str, ...] = ()
    transport: str = "http"
    is_minerva: bool = False
    authoritative_minerva: bool = False
    download_supported: bool = True
    display_label: str = ""
    cli_label: str = ""
    accepts_enabled: bool = False


SOURCE_SPECS: tuple[SourceSpec, ...] = (
    SourceSpec(
        name="minerva_http",
        module="retrofetch.sources.minerva_http",
        cls_name="MinervaHttpSource",
        slug_field="minerva_path",
        is_minerva=True,
        authoritative_minerva=True,
        display_label="Minerva",
        cli_label="minerva",
    ),
    SourceSpec(
        name="minerva_torrent",
        module="retrofetch.sources.minerva_torrent",
        cls_name="MinervaTorrentSource",
        slug_field="minerva_path",
        transport="torrent",
        is_minerva=True,
        authoritative_minerva=True,
        accepts_enabled=True,
        display_label="Torrent",
        cli_label="minerva",
    ),
    SourceSpec(
        name="archive_org",
        module="retrofetch.sources.archive_org",
        cls_name="ArchiveOrgSource",
        slug_field="archive_org_identifier",
        display_label="Archive.org",
        cli_label="archive_org",
    ),
    SourceSpec(
        name="romsfun",
        module="retrofetch.sources.romsfun",
        cls_name="RomsfunSource",
        slug_field="romsfun_slug",
        display_label="RomsFun",
        cli_label="romsfun",
    ),
    SourceSpec(
        name="romsretro",
        module="retrofetch.sources.romsretro",
        cls_name="RomsretroSource",
        slug_field="romsretro_slug",
        display_label="RomsRetro",
        cli_label="romsretro",
    ),
    SourceSpec(
        name="coolrom",
        module="retrofetch.sources.coolrom",
        cls_name="CoolROMSource",
        slug_field="coolrom_slug",
        download_supported=False,
        display_label="CoolROM",
        cli_label="coolrom",
    ),
    SourceSpec(
        name="vimm",
        module="retrofetch.sources.vimm",
        cls_name="VimmSource",
        slug_field="vimm_slug",
        download_supported=False,
        display_label="Vimm",
        cli_label="vimm",
    ),
    SourceSpec(
        name="romsim",
        module="retrofetch.sources.romsim",
        cls_name="RomsimSource",
        consoles=("switch", "switch2"),
        display_label="RomsIM",
        cli_label="romsim",
    ),
    SourceSpec(
        name="romslab",
        module="retrofetch.sources.romslab",
        cls_name="RomsLabSource",
        consoles=("switch", "switch2", "ps5", "xboxseriesx"),
        display_label="RomsLab",
        cli_label="romslab",
    ),
    SourceSpec(
        name="telegram",
        module="retrofetch.sources.telegram_channel",
        cls_name="TelegramChannelSource",
        consoles=("switch",),
        display_label="Telegram",
        cli_label="telegram",
    ),
)

SOURCE_SPECS_BY_NAME: dict[str, SourceSpec] = {
    spec.name: spec for spec in SOURCE_SPECS
}


def has_minerva_paths(console_entry: Mapping[str, Any]) -> bool:
    """Return True if the console has at least one non-empty Minerva path."""
    primary = console_entry.get("minerva_path")
    if isinstance(primary, str) and bool(primary.strip().strip("/")):
        return True
    supplements = console_entry.get("minerva_paths")
    if isinstance(supplements, Sequence) and not isinstance(
        supplements, (str, bytes)
    ):
        return any(
            isinstance(value, str) and bool(value.strip().strip("/"))
            for value in supplements
        )
    return False


def source_supports_console(
    spec: SourceSpec, console_entry: Mapping[str, Any]
) -> bool:
    """Return whether a source adapter can serve the given console entry."""
    if spec.is_minerva:
        return has_minerva_paths(console_entry)
    if spec.slug_field:
        return bool(console_entry.get(spec.slug_field))
    shortname = str(console_entry.get("shortname") or "")
    return shortname in spec.consoles


def available_sources(
    console_entry: Mapping[str, Any],
    *,
    display: bool = False,
    torrent_mode: str | None = None,
) -> list[str]:
    """Return deduplicated source labels supported for a console entry."""
    labels: list[str] = []
    seen: set[str] = set()
    for spec in SOURCE_SPECS:
        if display and spec.transport == "torrent":
            continue
        if not source_supports_console(spec, console_entry):
            continue
        label = (
            (spec.display_label or spec.name)
            if display
            else (spec.cli_label or spec.name)
        )
        if label not in seen:
            seen.add(label)
            labels.append(label)
    if (
        display
        and torrent_mode is not None
        and torrent_mode != "disabled"
        and has_minerva_paths(console_entry)
    ):
        torrent_label = f"Torrent ({torrent_mode})"
        if torrent_label not in seen:
            labels.append(torrent_label)
    return labels


def has_browse_provider(console_entry: Mapping[str, Any]) -> bool:
    """Return True if a supported console has at least one configured provider."""
    if not is_supported_class(str(console_entry.get("class", ""))):
        return False
    return any(
        source_supports_console(spec, console_entry) for spec in SOURCE_SPECS
    )


def is_torrent_source(name: str) -> bool:
    spec = SOURCE_SPECS_BY_NAME.get(name)
    return spec is not None and spec.transport == "torrent"


def is_authoritative_empty(
    name: str, console_entry: Mapping[str, Any]
) -> bool:
    spec = SOURCE_SPECS_BY_NAME.get(name)
    return (
        spec is not None
        and spec.authoritative_minerva
        and has_minerva_paths(console_entry)
    )


def resolve_source_factory(factory: SourceFactory) -> Callable[..., Any]:
    if isinstance(factory, tuple):
        mod_path, cls_name = factory
        return cast(
            "Callable[..., Any]",
            getattr(importlib.import_module(mod_path), cls_name),
        )
    return factory


def load_source_class(name: str) -> type[SourceAdapter] | None:
    spec = SOURCE_SPECS_BY_NAME.get(name)
    if spec is None:
        return None
    return cast(
        "type[SourceAdapter]",
        getattr(importlib.import_module(spec.module), spec.cls_name),
    )


def download_source_factories() -> dict[str, SourceFactory]:
    return {
        spec.name: (spec.module, spec.cls_name)
        for spec in SOURCE_SPECS
        if spec.download_supported
    }


def ranker_source_factories() -> dict[str, SourceFactory]:
    return {
        spec.name: (spec.module, spec.cls_name) for spec in SOURCE_SPECS
    }


def instantiate_source(
    factory: SourceFactory,
    console_entry: dict[str, Any],
    *,
    source_name: str = "",
    allow_torrent: bool = True,
) -> SourceAdapter:
    cls_or_fn = resolve_source_factory(factory)
    spec = SOURCE_SPECS_BY_NAME.get(source_name)
    if spec is not None and spec.accepts_enabled:
        return cast(
            "SourceAdapter",
            cls_or_fn(console_entry, enabled=allow_torrent),
        )
    return cast("SourceAdapter", cls_or_fn(console_entry))
