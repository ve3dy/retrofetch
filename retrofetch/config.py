"""Configuration helpers.

All YAML I/O for user-facing config files (`config.yml`, `overrides.yml`,
`consoles.yml`) goes through the module-level ``_yaml_rt`` round-trip loader so
that comments and formatting survive a load/save cycle.

Line-ending policy: ``save_config`` and ``save_overrides`` always emit LF
(``newline="\n"``) regardless of the source file's original line endings. Users
whose ``config.yml`` was originally CRLF (Windows default) will see it become
LF after the first TUI save. This matches ruamel.yaml's native output and
modern editor conventions; preserving the source's CRLF would require an extra
detection step that this project deliberately avoids.
"""

from __future__ import annotations

import io
import os
from pathlib import Path
from typing import Any, Literal

from pydantic import BaseModel, Field, ValidationError
from ruamel.yaml import YAML, YAMLError

from retrofetch import _resources
from retrofetch._fs import atomic_write_text

SUPPORTED_CONSOLE_CLASSES: frozenset[str] = frozenset({"A", "B", "C"})

_yaml_rt = YAML(typ="rt")
_yaml_rt.preserve_quotes = True
_yaml_rt.indent(mapping=2, sequence=4, offset=2)
_yaml_rt.width = 4096


def is_supported_class(klass: str | None) -> bool:
    return klass in SUPPORTED_CONSOLE_CLASSES


class ConfigError(Exception):
    """Raised when user-facing config fails to load or validate."""


class Config(BaseModel):
    roms_root: Path
    bios_root: Path = Path("BIOS")
    cache_dir: Path = Path(".cache")
    log_file: Path = Path("retrofetch.log")
    default_limit: int = Field(default=75, ge=1, le=1000)
    dry_run: bool = False
    region_priority: list[str] = Field(
        default_factory=lambda: ["USA", "World", "Europe", "Japan"]
    )
    exclude_keywords: list[str] = Field(
        default_factory=lambda: [
            "(Beta)",
            "(Proto)",
            "(Demo)",
            "(Sample)",
            "(Kiosk)",
            "(Trade Demo)",
        ]
    )
    max_game_size_gb: float | None = None
    max_concurrent_downloads: int = Field(default=3, ge=1, le=16)
    extract_archives: bool = False
    torrent_mode: Literal["managed", "existing", "disabled"] = "managed"
    qbittorrent_path: Path | None = None
    qbittorrent_url: str = "http://127.0.0.1:8080"
    source_fallback_by_class: dict[str, list[str]] = Field(
        default_factory=lambda: {
            "A": ["minerva_torrent", "archive_org", "romsfun", "romsretro"],
            "B": ["minerva_torrent", "archive_org", "romsretro"],
            "C": [
                "minerva_torrent",
                "archive_org",
                "romsim",
                "romslab",
                "telegram",
                "romsfun",
                "romsretro",
            ],
        }
    )
    ranking_sources_by_class: dict[str, list[str]] = Field(
        default_factory=lambda: {
            "A": ["minerva_http", "archive_org", "romsfun", "romsretro"],
            "B": ["minerva_http", "archive_org", "romsretro"],
            "C": [
                "minerva_http",
                "archive_org",
                "telegram",
                "romslab",
                "romsim",
                "romsfun",
                "romsretro",
            ],
        }
    )


class ConsoleOverride(BaseModel):
    include: list[str] = Field(default_factory=list)
    exclude: list[str] = Field(default_factory=list)
    limit: int | None = None
    region_priority: list[str] | None = None


def user_config_dir() -> Path:
    """Writable per-user directory used by the standalone application."""
    if os.name == "nt":
        base = Path(os.environ.get("LOCALAPPDATA", Path.home() / "AppData" / "Local"))
        return base / "Retrofetch"
    base = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config"))
    return base / "retrofetch"


def user_config_path() -> Path:
    return user_config_dir() / "config.yml"


def default_library_root() -> Path:
    return Path.home() / "Retrofetch" / "ROMs"


def resolve_data_path(name: str) -> Path:
    cwd_candidate = Path.cwd() / name
    if cwd_candidate.exists():
        return cwd_candidate
    return _resources.find_data_file(name)


def resolve_config_path(explicit: Path | None = None) -> Path:
    if explicit is not None:
        return explicit
    local = Path("config.yml")
    if local.exists():
        return local
    user_cfg = user_config_path()
    if user_cfg.exists():
        return user_cfg
    return local


def load_yaml_rt(path: Path) -> Any:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise ConfigError(f"Failed to read {path}: {exc}") from exc
    try:
        return _yaml_rt.load(text)
    except YAMLError as exc:
        mark = getattr(exc, "problem_mark", None)
        loc = f"{mark.line + 1}:{mark.column + 1}" if mark else "?"
        problem = getattr(exc, "problem", str(exc))
        raise ConfigError(f"Invalid YAML in {path}:{loc}: {problem}") from exc


def load_consoles(path: Path | None = None) -> dict[str, Any]:
    if path is None:
        try:
            resolved = resolve_data_path("consoles.yml")
        except FileNotFoundError as exc:
            raise ConfigError(str(exc)) from exc
    else:
        resolved = Path(path)
    if not resolved.exists():
        raise ConfigError(f"Consoles file not found: {resolved}")
    raw = load_yaml_rt(resolved)
    if not isinstance(raw, dict) or not isinstance(raw.get("consoles"), list):
        raise ConfigError(
            f"Invalid consoles file {resolved}: expected a mapping with a 'consoles' list"
        )
    return raw


def load_config(path: Path = Path("config.yml")) -> Config:
    if not path.exists():
        raise ConfigError(
            f"Config file not found: {path}. Run 'retrofetch init' to create a default."
        )
    raw = load_yaml_rt(path)
    if raw is None:
        raw = {}
    if not isinstance(raw, dict):
        raise ConfigError(
            f"Config in {path} must be a mapping, got {type(raw).__name__}"
        )
    try:
        return Config(**raw)
    except ValidationError as exc:
        errors = "; ".join(
            f"{'.'.join(str(x) for x in e['loc'])}: {e['msg']}" for e in exc.errors()
        )
        raise ConfigError(f"Config validation failed in {path}: {errors}") from exc


def load_overrides(path: Path = Path("overrides.yml")) -> dict[str, ConsoleOverride]:
    if not path.exists():
        return {}
    raw = load_yaml_rt(path)
    if raw is None:
        return {}
    consoles = raw.get("consoles", {}) if isinstance(raw, dict) else {}
    if not isinstance(consoles, dict):
        raise ConfigError(f"overrides.consoles in {path} must be a mapping")
    result: dict[str, ConsoleOverride] = {}
    for shortname, override_data in consoles.items():
        if override_data is None:
            override_data = {}
        if not isinstance(override_data, dict):
            raise ConfigError(
                f"Override for console '{shortname}' in {path} must be a mapping, "
                f"got {type(override_data).__name__}"
            )
        try:
            result[shortname] = ConsoleOverride(**override_data)
        except ValidationError as exc:
            errors = "; ".join(
                f"{'.'.join(str(x) for x in e['loc'])}: {e['msg']}"
                for e in exc.errors()
            )
            raise ConfigError(
                f"Override validation failed for console '{shortname}' in {path}: {errors}"
            ) from exc
    return result


def _atomic_dump(path: Path, data) -> None:
    buf = io.StringIO()
    _yaml_rt.dump(data, buf)
    atomic_write_text(path, buf.getvalue(), fsync=True)


def save_config(path: Path, data) -> None:
    """Atomic LF-normalized save of a loaded round-trip object.

    ``data`` should be a ruamel.yaml ``CommentedMap`` (or equivalent
    round-trippable structure) previously obtained via ``_yaml_rt.load``.
    Writes are atomic via ``atomic_write_text`` (unique sibling temp file,
    ``fsync``, then ``os.replace``).
    """
    _atomic_dump(path, data)


def save_overrides(path: Path, data) -> None:
    """Atomic LF-normalized save of a loaded round-trip object.

    ``data`` should be a ruamel.yaml ``CommentedMap`` (or equivalent
    round-trippable structure) previously obtained via ``_yaml_rt.load``.
    Writes are atomic via ``atomic_write_text`` (unique sibling temp file,
    ``fsync``, then ``os.replace``).
    """
    _atomic_dump(path, data)
