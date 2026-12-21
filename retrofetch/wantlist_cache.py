from __future__ import annotations

import html
import json
import logging
import shutil
import threading
from collections import OrderedDict
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

# NOTE: ``get_wantlist`` is looked up indirectly via the ranker module each call
# (see ``get_or_fetch_wantlist``) so monkey-patches at ``retrofetch.ranker.get_wantlist``
# keep flowing through, which matters for the existing wave1-4 pilot harness.
from retrofetch import ranker as _ranker
from retrofetch._fs import atomic_write_text
from retrofetch.catalog import CATALOG_SCHEMA_VERSION
from retrofetch.config import Config, ConsoleOverride

log = logging.getLogger(__name__)

DEFAULT_TTL_HOURS: int = 24
# How long an "empty result" marker stays active before we retry the fetch.
# Shorter than DEFAULT_TTL_HOURS so users see their consoles recover quickly
# after a transient outage, but long enough that the sidebar stays accurately
# dim across a normal session.
EMPTY_MARKER_TTL_HOURS: int = 2

_fetch_state_lock = threading.Lock()
_fetch_locks: dict[tuple[Path, str], threading.Lock] = {}
_cache_generations: dict[tuple[Path, str], int] = {}

_MEM_CACHE_MAX = 64
_mem_cache_lock = threading.Lock()
_MEM_CACHE: OrderedDict[tuple[Path, str], tuple[int, int, CachedWantlist]] = (
    OrderedDict()
)


@dataclass(frozen=True)
class CachedWantlist:
    console: str
    titles: list[str]
    cached_at: datetime
    ttl_hours: int


def cache_path(cache_dir: Path, console_shortname: str) -> Path:
    return cache_dir / "wantlists" / f"{console_shortname}.json"


def _cache_key(cache_dir: Path, shortname: str) -> tuple[Path, str]:
    return (Path(cache_dir).resolve(), shortname)


def _fetch_lock(key: tuple[Path, str]) -> threading.Lock:
    with _fetch_state_lock:
        return _fetch_locks.setdefault(key, threading.Lock())


def _clone_entry(entry: CachedWantlist) -> CachedWantlist:
    return CachedWantlist(
        console=entry.console,
        titles=list(entry.titles),
        cached_at=entry.cached_at,
        ttl_hours=entry.ttl_hours,
    )


def _is_expired(entry: CachedWantlist, now: datetime | None = None) -> bool:
    current = datetime.now(timezone.utc) if now is None else now
    return current > entry.cached_at + timedelta(hours=entry.ttl_hours)


def _put_mem_cache(
    key: tuple[Path, str],
    stat_sig: tuple[int, int],
    entry: CachedWantlist,
) -> None:
    _MEM_CACHE[key] = (stat_sig[0], stat_sig[1], _clone_entry(entry))
    _MEM_CACHE.move_to_end(key)
    while len(_MEM_CACHE) > _MEM_CACHE_MAX:
        _MEM_CACHE.popitem(last=False)


def _parse_cached(raw: Any) -> CachedWantlist | None:
    if not isinstance(raw, dict):
        return None
    if raw.get("schema_version") != CATALOG_SCHEMA_VERSION:
        return None

    console = raw.get("console")
    titles = raw.get("titles")
    cached_at_raw = raw.get("cached_at")
    ttl_hours = raw.get("ttl_hours")

    if not isinstance(console, str):
        return None
    if not isinstance(titles, list) or not all(
        isinstance(title, str) for title in titles
    ):
        return None
    if not isinstance(cached_at_raw, str):
        return None
    if not isinstance(ttl_hours, int) or isinstance(ttl_hours, bool):
        return None

    try:
        cached_at = datetime.fromisoformat(cached_at_raw)
    except ValueError:
        return None
    if cached_at.tzinfo is None:
        return None

    return CachedWantlist(
        console=console,
        titles=list(titles),
        cached_at=cached_at.astimezone(timezone.utc),
        ttl_hours=ttl_hours,
    )


def load_cached(cache_dir: Path, shortname: str) -> CachedWantlist | None:
    path = cache_path(cache_dir, shortname)
    key = _cache_key(cache_dir, shortname)
    with _fetch_state_lock:
        gen = _cache_generations.get(key, 0)
    try:
        st = path.stat()
    except FileNotFoundError:
        with _mem_cache_lock:
            _MEM_CACHE.pop(key, None)
        return None
    except OSError as exc:
        log.debug("wantlist_cache: stat failed for %s: %s", shortname, exc)
        return None

    with _mem_cache_lock:
        cached_item = _MEM_CACHE.get(key)
        if (
            cached_item is not None
            and cached_item[0] == st.st_mtime_ns
            and cached_item[1] == st.st_size
        ):
            _MEM_CACHE.move_to_end(key)
            mem_entry: CachedWantlist | None = _clone_entry(cached_item[2])
        else:
            mem_entry = None

    if mem_entry is not None:
        if _is_expired(mem_entry):
            with _mem_cache_lock:
                _MEM_CACHE.pop(key, None)
            _delete_cache_file(path)
            return None
        return mem_entry

    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        with _mem_cache_lock:
            _MEM_CACHE.pop(key, None)
        return None
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        log.debug("wantlist_cache: load failed for %s: %s", shortname, exc)
        with _mem_cache_lock:
            _MEM_CACHE.pop(key, None)
        _delete_cache_file(path)
        return None

    entry = _parse_cached(raw)
    if entry is None:
        with _mem_cache_lock:
            _MEM_CACHE.pop(key, None)
        _delete_cache_file(path)
        return None

    if _is_expired(entry):
        with _mem_cache_lock:
            _MEM_CACHE.pop(key, None)
        _delete_cache_file(path)
        return None

    with _fetch_state_lock:
        if _cache_generations.get(key, 0) != gen:
            return None
        with _mem_cache_lock:
            _put_mem_cache(key, (st.st_mtime_ns, st.st_size), entry)

    return _clone_entry(entry)


def _write_cached(
    cache_dir: Path,
    entry: CachedWantlist,
    *,
    expected_generation: int | None = None,
) -> None:
    path = cache_path(cache_dir, entry.console)
    normalized = CachedWantlist(
        console=entry.console,
        titles=list(entry.titles),
        cached_at=entry.cached_at.astimezone(timezone.utc),
        ttl_hours=entry.ttl_hours,
    )
    payload = {
        "schema_version": CATALOG_SCHEMA_VERSION,
        "cached_at": normalized.cached_at.isoformat(),
        "ttl_hours": normalized.ttl_hours,
        "console": normalized.console,
        "titles": list(normalized.titles),
    }

    st = atomic_write_text(
        path,
        json.dumps(payload, separators=(",", ":"), ensure_ascii=False),
        fsync=False,
    )
    key = _cache_key(cache_dir, normalized.console)
    if expected_generation is None:
        with _mem_cache_lock:
            _put_mem_cache(key, (st.st_mtime_ns, st.st_size), normalized)
        return

    stale = False
    with _fetch_state_lock:
        if _cache_generations.get(key, 0) != expected_generation:
            stale = True
        else:
            with _mem_cache_lock:
                _put_mem_cache(key, (st.st_mtime_ns, st.st_size), normalized)
    if stale:
        _delete_cache_file(path)


def save_cached(cache_dir: Path, entry: CachedWantlist) -> None:
    _write_cached(cache_dir, entry)


def invalidate(cache_dir: Path, shortname: str) -> None:
    key = _cache_key(cache_dir, shortname)
    with _fetch_state_lock:
        _cache_generations[key] = _cache_generations.get(key, 0) + 1
    with _mem_cache_lock:
        _MEM_CACHE.pop(key, None)
    path = cache_path(cache_dir, shortname)
    try:
        path.unlink()
    except FileNotFoundError:
        pass
    # Clearing the cache also clears any prior empty-marker so the user's
    # manual retry starts from a clean slate.
    clear_empty_marker(cache_dir, shortname)


def invalidate_all(cache_dir: Path) -> None:
    """Clear fetched wantlists so a new TUI session starts fresh."""
    resolved = Path(cache_dir).resolve()
    with _fetch_state_lock:
        for key in set(_cache_generations) | set(_fetch_locks):
            if key[0] == resolved:
                _cache_generations[key] = _cache_generations.get(key, 0) + 1
    with _mem_cache_lock:
        for key in [k for k in _MEM_CACHE if k[0] == resolved]:
            _MEM_CACHE.pop(key, None)
    for directory in ("wantlists", "empty_marks"):
        shutil.rmtree(cache_dir / directory, ignore_errors=True)


def _empty_marker_path(cache_dir: Path, shortname: str) -> Path:
    return cache_dir / "empty_marks" / f"{shortname}.json"


def _delete_cache_file(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        return
    except OSError as exc:
        log.debug("wantlist_cache: failed to delete invalid cache %s: %s", path, exc)


def mark_empty(cache_dir: Path, shortname: str) -> None:
    """Record that a recent fetch for ``shortname`` returned zero titles.

    The UI reads this via ``is_recently_empty`` to color the sidebar row grey.
    Silently swallows I/O errors so a failed marker write never blocks the
    fetch path.
    """
    path = _empty_marker_path(cache_dir, shortname)
    payload = {
        "schema_version": CATALOG_SCHEMA_VERSION,
        "recorded_at": datetime.now(timezone.utc).isoformat(),
        "ttl_hours": EMPTY_MARKER_TTL_HOURS,
        "console": shortname,
    }
    try:
        atomic_write_text(
            path,
            json.dumps(payload, separators=(",", ":"), ensure_ascii=False),
            fsync=False,
        )
    except OSError as exc:
        log.debug("wantlist_cache: mark_empty failed for %s: %s", shortname, exc)


def clear_empty_marker(cache_dir: Path, shortname: str) -> None:
    """Idempotent delete of any prior empty-marker for ``shortname``."""
    try:
        _empty_marker_path(cache_dir, shortname).unlink()
    except FileNotFoundError:
        return
    except OSError as exc:
        log.debug(
            "wantlist_cache: clear_empty_marker failed for %s: %s", shortname, exc
        )


def is_recently_empty(cache_dir: Path, shortname: str) -> bool:
    """Return True iff a recent empty-marker exists and is within TTL."""
    path = _empty_marker_path(cache_dir, shortname)
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return False
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        _delete_cache_file(path)
        return False
    if not isinstance(raw, dict):
        _delete_cache_file(path)
        return False
    if raw.get("schema_version") != CATALOG_SCHEMA_VERSION:
        _delete_cache_file(path)
        return False
    recorded_raw = raw.get("recorded_at")
    ttl_hours = raw.get("ttl_hours", EMPTY_MARKER_TTL_HOURS)
    if (
        not isinstance(recorded_raw, str)
        or not isinstance(ttl_hours, int)
        or isinstance(ttl_hours, bool)
    ):
        _delete_cache_file(path)
        return False
    try:
        recorded = datetime.fromisoformat(recorded_raw)
    except ValueError:
        _delete_cache_file(path)
        return False
    if recorded.tzinfo is None:
        _delete_cache_file(path)
        return False
    now = datetime.now(timezone.utc)
    is_fresh = now <= recorded + timedelta(hours=ttl_hours)
    if not is_fresh:
        _delete_cache_file(path)
    return is_fresh


def project_wantlist_titles(
    titles: list[str], overrides: ConsoleOverride | None, limit: int | None
) -> list[str]:
    excluded = {title.casefold() for title in (overrides.exclude if overrides else [])}
    filtered = [title for title in titles if title.casefold() not in excluded]
    if limit is not None and limit > 0:
        return filtered[:limit]
    return filtered


def get_or_fetch_wantlist(
    console_entry: dict[str, object],
    overrides: ConsoleOverride | None,
    config: Config,
    limit: int | None,
    force_refresh: bool = False,
) -> tuple[list[str], bool]:
    shortname = str(console_entry.get("shortname", ""))
    cache_dir = Path(config.cache_dir)
    if not force_refresh:
        hit = load_cached(cache_dir, shortname)
        if hit is not None:
            return (
                project_wantlist_titles(list(hit.titles), overrides, limit),
                True,
            )
    key = _cache_key(cache_dir, shortname)
    with _fetch_lock(key):
        if not force_refresh:
            hit = load_cached(cache_dir, shortname)
            if hit is not None:
                return (
                    project_wantlist_titles(list(hit.titles), overrides, limit),
                    True,
                )

        with _fetch_state_lock:
            generation = _cache_generations.get(key, 0)

        ranking_override = None
        if overrides is not None and overrides.region_priority:
            ranking_override = ConsoleOverride(
                region_priority=list(overrides.region_priority)
            )

        # Re-resolve through the module to honor monkey-patches at call time.
        # Always fetch/cache the full raw browse catalog; callers apply their own
        # preview/download limits so a short preview never poisons the cache.
        raw_titles = _ranker.get_wantlist(
            console_entry=console_entry,
            overrides=ranking_override,
            config=config,
            limit=0,
        )
        titles = [html.unescape(t) for t in raw_titles]

        # Cache writes share the invalidation generation so an older threaded
        # fetch can never restore data after the user requested a refresh.
        # Perform disk I/O under the per-key fetch lock rather than holding
        # `_fetch_state_lock` globally across filesystem writes.
        with _fetch_state_lock:
            should_persist = generation == _cache_generations.get(key, 0)

        if should_persist:
            if titles:
                clear_empty_marker(cache_dir, shortname)
                entry = CachedWantlist(
                    console=shortname,
                    titles=list(titles),
                    cached_at=datetime.now(timezone.utc),
                    ttl_hours=DEFAULT_TTL_HOURS,
                )
                try:
                    _write_cached(
                        cache_dir, entry, expected_generation=generation
                    )
                except OSError as exc:
                    log.warning(
                        "wantlist_cache: save failed for %s: %s", shortname, exc
                    )
            else:
                log.info(
                    "wantlist_cache: empty result for %s - recording short-lived marker",
                    shortname,
                )
                mark_empty(cache_dir, shortname)

        return (project_wantlist_titles(titles, overrides, limit), False)
