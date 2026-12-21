"""DAT acquisition and bundled snapshot."""

from __future__ import annotations

from pathlib import Path
from typing import Any

from retrofetch.config import is_supported_class


def find_dat_for_console(
    shortname: str,
    consoles_yml: dict[str, Any],
    dats_dir: Path | None = None,
) -> Path | None:
    if dats_dir is None:
        from retrofetch import _resources

        dats_dir = _resources.find_data_file("dats")
    consoles = consoles_yml.get("consoles", [])
    seen: set[str] = set()
    current = shortname
    while current not in seen:
        seen.add(current)
        entry = next((c for c in consoles if c.get("shortname") == current), None)
        if entry is None:
            return None
        if not is_supported_class(entry.get("class")):
            return None
        parent_short = entry.get("region_alias_of")
        if parent_short and not entry.get("dat_system"):
            current = parent_short
            continue
        subdir = "redump" if entry.get("cd_based") else "no-intro"
        candidate = Path(dats_dir) / subdir / f"{current}.dat"
        if candidate.exists():
            return candidate
        dat_system = entry.get("dat_system")
        if dat_system:
            alt = Path(dats_dir) / subdir / f"{dat_system}.dat"
            if alt.exists():
                return alt
        return None
    return None


def bootstrap_dats(dats_dir: Path = Path("dats")) -> None:
    dats_dir = Path(dats_dir)
    dats_dir.mkdir(parents=True, exist_ok=True)
    (dats_dir / "no-intro").mkdir(exist_ok=True)
    (dats_dir / "redump").mkdir(exist_ok=True)
