from __future__ import annotations

import logging
from concurrent.futures import ThreadPoolExecutor

from retrofetch.config import Config, ConsoleOverride
from retrofetch.sources import SourceAdapter
from retrofetch.sources.registry import (
    SourceFactory,
    has_minerva_paths,
    is_authoritative_empty,
    ranker_source_factories,
    resolve_source_factory,
)

logger = logging.getLogger(__name__)

_SOURCE_FACTORIES: dict[str, SourceFactory] = ranker_source_factories()


def _close_source(source: object) -> None:
    close_fn = getattr(source, "close", None)
    if callable(close_fn):
        try:
            close_fn()
        except OSError:
            pass


def _should_aggregate_sources(console_entry: dict[str, object]) -> bool:
    return not has_minerva_paths(console_entry)


def _build_source(
    source_name: str,
    source_entry: dict[str, object],
    class_key: str,
    shortname: object,
) -> SourceAdapter | None:
    spec = _SOURCE_FACTORIES.get(source_name)
    if spec is None:
        logger.warning("ranker: unknown source %s for class %s", source_name, class_key)
        return None
    try:
        factory = resolve_source_factory(spec)
        source = factory(source_entry)
    except Exception as exc:  # noqa: BLE001 - isolate provider init failures
        logger.error(
            "ranker: %s init failed for %s: %s",
            source_name,
            shortname,
            type(exc).__name__,
        )
        return None
    if not getattr(source, "enabled", True):
        _close_source(source)
        return None
    return source


def _fetch_from_source(
    source_name: str,
    source: SourceAdapter,
    shortname: object,
    limit: int,
    region_priority: list[str],
) -> list[str] | None:
    try:
        return source.list_popular(limit=limit, region_priority=region_priority)
    except Exception as exc:  # noqa: BLE001 - omit provider tracebacks/credentials
        # Provider errors may contain credentials; omit raw text and tracebacks.
        logger.error(
            "ranker: %s list_popular failed for %s: %s",
            source_name,
            shortname,
            type(exc).__name__,
        )
        return None
    finally:
        _close_source(source)


def get_wantlist(
    console_entry: dict[str, object],
    overrides: ConsoleOverride | None,
    config: Config,
    limit: int,
) -> list[str]:
    """Return the raw ranked browse catalog for a console.

    Include/exclude overrides are intentionally not applied here. Use
    resolve_download_set() for the final download queue.
    """

    class_key = str(console_entry.get("class", ""))
    source_order = (config.ranking_sources_by_class or {}).get(class_key, [])
    region_priority = (
        overrides.region_priority if overrides and overrides.region_priority else None
    ) or config.region_priority
    source_entry = dict(console_entry)
    source_entry["exclude_keywords"] = list(config.exclude_keywords)

    shortname = console_entry.get("shortname")
    aggregate = _should_aggregate_sources(source_entry)
    seen: set[str] = set()
    result: list[str] = []

    def append_unique(fetched: list[str]) -> bool:
        for title in fetched:
            key = title.casefold()
            if key in seen:
                continue
            seen.add(key)
            result.append(title)
            if limit > 0 and len(result) >= limit:
                return True
        return False

    if aggregate and limit <= 0:
        active: list[tuple[str, SourceAdapter]] = []
        dispatched: set[int] = set()
        try:
            for source_name in source_order:
                source = _build_source(source_name, source_entry, class_key, shortname)
                if source is not None:
                    active.append((source_name, source))
            if len(active) > 1:
                with ThreadPoolExecutor(max_workers=len(active)) as pool:
                    futures = []
                    for source_name, source in active:
                        fut = pool.submit(
                            _fetch_from_source,
                            source_name,
                            source,
                            shortname,
                            limit,
                            region_priority,
                        )
                        dispatched.add(id(source))
                        futures.append((source_name, fut))
                    batches = [(name, future.result()) for name, future in futures]
            elif active:
                source_name, source = active[0]
                dispatched.add(id(source))
                batches = [
                    (
                        source_name,
                        _fetch_from_source(
                            source_name, source, shortname, limit, region_priority
                        ),
                    )
                ]
            else:
                batches = []
        finally:
            for _, source in active:
                if id(source) not in dispatched:
                    _close_source(source)

        for source_name, fetched in batches:
            if fetched:
                logger.info(
                    "ranker: %s supplied %d titles for %s",
                    source_name,
                    len(fetched),
                    shortname,
                )
                append_unique(fetched)
        return result

    for source_name in source_order:
        source = _build_source(source_name, source_entry, class_key, shortname)
        if source is None:
            continue
        fetched = _fetch_from_source(
            source_name, source, shortname, limit, region_priority
        )
        if fetched is None:
            continue
        if fetched or is_authoritative_empty(source_name, source_entry):
            logger.info(
                "ranker: %s supplied %d titles for %s",
                source_name,
                len(fetched),
                shortname,
            )
            if append_unique(fetched) or not aggregate:
                break
    return result


def resolve_download_set(
    titles: list[str],
    override: ConsoleOverride | None,
    limit: int,
) -> list[str]:
    """Resolve the actual download queue from a raw catalog and overrides.

    If include is non-empty, the queue is exactly include minus exclude with
    include order preserved. Missing include titles are kept so user-authored
    overrides can still be attempted by exact source lookup.
    """

    include = list(override.include if override else [])
    exclude = {title.casefold() for title in (override.exclude if override else [])}
    catalog_keys = {title.casefold() for title in titles}

    if include:
        result: list[str] = []
        seen: set[str] = set()
        for title in include:
            key = title.casefold()
            if key in seen or key in exclude:
                continue
            seen.add(key)
            if key not in catalog_keys:
                logger.warning("ranker: included title not found in catalog: %s", title)
            result.append(title)
        return result

    result = []
    seen = set()
    for title in titles:
        key = title.casefold()
        if key in seen or key in exclude:
            continue
        seen.add(key)
        result.append(title)
        if limit > 0 and len(result) >= limit:
            break
    return result
