"""romsretro.com source adapter."""

from __future__ import annotations

from typing import Any

from retrofetch.sources.romsfun import RomsfunSource

_BASE_URL = "https://romsretro.com/roms/"
_SOURCE_NAME = "romsretro"


class RomsretroSource(RomsfunSource):
    name = _SOURCE_NAME

    def __init__(self, console_entry: dict[str, Any], base_url: str = _BASE_URL):
        super().__init__(console_entry, base_url=base_url)
        self.slug = console_entry.get("romsretro_slug") or console_entry.get(
            "romsfun_slug"
        )
