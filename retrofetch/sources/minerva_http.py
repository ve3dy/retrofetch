from __future__ import annotations

import importlib
import logging
import posixpath
import re
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, quote, unquote, urljoin, urlsplit, urlunsplit

import httpx

from retrofetch.catalog import CatalogEntry, CatalogFile, build_catalog
from retrofetch.config import Config
from retrofetch.events import EventBus
from retrofetch.http import active_stop_event
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._http_helpers import (
    PooledHttpMixin,
    download_catalog_files,
    safe_dest_path,
)

logger = logging.getLogger(__name__)

_SOURCE_NAME = "minerva_http"
_BASE_URL = "https://minerva-archive.org/browse/"
_MAX_CATALOG_FILES = 20_000
_MAX_CATALOG_PAGES = 200
_HTML_PARSER_CLS: Any = None
_HTML_PARSER_LOCK = threading.Lock()
_SIZE_RE = re.compile(
    r"(?P<num>\d+(?:\.\d+)?)\s*(?P<unit>B|KiB|MiB|GiB|KB|MB|GB)",
    re.IGNORECASE,
)
_ARCHIVE_SUFFIXES = (".zip", ".7z", ".rar")
_FALLBACK_FILE_SUFFIXES = (
    ".7z",
    ".zip",
    ".rar",
    ".iso",
    ".chd",
    ".rvz",
    ".wbfs",
    ".bin",
    ".cue",
    ".nes",
    ".sfc",
    ".smc",
    ".gb",
    ".gbc",
    ".gba",
    ".vb",
)


class _DirectoryEntry:
    def __init__(self, name: str, url: str, *, size: int | None, is_dir: bool) -> None:
        self.name = name
        self.url = url
        self.size = size
        self.is_dir = is_dir


def effective_minerva_paths(console_entry: dict[str, Any]) -> list[str]:
    primary = console_entry.get("minerva_path")
    if not isinstance(primary, str):
        return []
    primary = primary.strip().strip("/")
    if not primary:
        return []
    roots = [primary]

    supplements = console_entry.get("minerva_paths")
    if not isinstance(supplements, list):
        return roots
    for value in supplements:
        if not isinstance(value, str):
            continue
        root = value.strip().strip("/")
        if root and root not in roots:
            roots.append(root)
    return roots


class MinervaHttpSource(PooledHttpMixin):
    name = _SOURCE_NAME

    def __init__(
        self,
        console_entry: dict[str, Any],
        base_url: str = _BASE_URL,
        timeout: float = 30.0,
    ):
        self._init_http_pool()
        self.console_entry = console_entry
        self.minerva_paths = effective_minerva_paths(console_entry)
        self.minerva_path = self.minerva_paths[0] if self.minerva_paths else None
        self.extensions = tuple(console_entry.get("extensions") or [])
        self.base_url = base_url.rstrip("/") + "/"
        self.timeout = timeout
        self.exclude_keywords = list(
            console_entry.get("exclude_keywords")
            or Config(roms_root=Path("ROMs")).exclude_keywords
        )
        self._catalog_cache: dict[tuple[str, ...], list[tuple[str, CatalogEntry]]] = {}
        self._catalog_index: dict[
            tuple[str, ...], dict[str, tuple[str, CatalogEntry]]
        ] = {}
        self._catalog_lock = threading.Lock()

    def bind_shared_cache(self, shared: dict[Any, Any]) -> None:
        key = (self.base_url, tuple(self.minerva_paths), tuple(self.exclude_keywords))
        bucket = shared.setdefault(
            ("minerva_http", key),
            {"cache": {}, "index": {}, "lock": threading.Lock()},
        )
        self._catalog_cache = bucket["cache"]
        self._catalog_index = bucket["index"]
        self._catalog_lock = bucket["lock"]

    @staticmethod
    def _html_parser(body: str) -> Any:
        global _HTML_PARSER_CLS
        parser_cls = _HTML_PARSER_CLS
        if parser_cls is None:
            with _HTML_PARSER_LOCK:
                parser_cls = _HTML_PARSER_CLS
                if parser_cls is None:
                    try:
                        parser_cls = importlib.import_module(
                            "selectolax.lexbor"
                        ).LexborHTMLParser
                    except ImportError:
                        try:
                            parser_cls = importlib.import_module(
                                "selectolax.parser"
                            ).HTMLParser
                        except ImportError as exc:
                            raise SourceUnavailable(
                                f"selectolax not installed: {exc}"
                            ) from exc
                    _HTML_PARSER_CLS = parser_cls
        return parser_cls(body)

    def _build_index_url(self, minerva_path: str | None = None) -> str | None:
        selected_path = self.minerva_path if minerva_path is None else minerva_path
        if not selected_path:
            return None
        path = str(selected_path).strip("/")
        quoted_path = "/".join(quote(part, safe="") for part in path.split("/"))
        return urljoin(self.base_url, quoted_path + "/")

    def _fetch_text(self, url: str) -> str:
        stop = active_stop_event()
        if stop is not None and stop.is_set():
            raise DownloadCancelled("download cancelled")
        try:
            with self._borrow_client(httpx_module=httpx) as client:
                resp = client.get(url)
        except httpx.HTTPError as exc:
            raise SourceUnavailable(
                f"minerva index unreachable ({type(exc).__name__})"
            ) from exc
        if resp.status_code == 404:
            raise SourceUnavailable("minerva index not found", retryable=False)
        if resp.status_code >= 500:
            raise SourceUnavailable(f"minerva server error {resp.status_code}")
        if resp.status_code != 200:
            raise SourceUnavailable(
                f"minerva unexpected status {resp.status_code}",
                retryable=resp.status_code in (408, 429),
            )
        return resp.text

    @staticmethod
    def _quote_url(url: str) -> str:
        parts = urlsplit(url)
        return urlunsplit(
            (
                parts.scheme,
                parts.netloc,
                quote(parts.path, safe="/:%"),
                quote(parts.query, safe="=&/%:+"),
                parts.fragment,
            )
        )

    @staticmethod
    def _node_text(node: Any) -> str:
        try:
            return str(node.text(separator=" ", strip=True))
        except TypeError:
            return str(node.text()).strip()
        except (AttributeError, RuntimeError, ValueError) as exc:
            # Parser errors may contain source content; log only their type.
            logger.debug("minerva node text unavailable: %s", type(exc).__name__)
            return ""

    @classmethod
    def _parse_size(cls, text: str) -> int | None:
        matches = list(_SIZE_RE.finditer(text))
        if not matches:
            return None
        match = matches[-1]
        value = float(match.group("num"))
        unit = match.group("unit").lower()
        multipliers = {
            "b": 1,
            "kb": 1_000,
            "mb": 1_000_000,
            "gb": 1_000_000_000,
            "kib": 1024,
            "mib": 1024**2,
            "gib": 1024**3,
        }
        return int(value * multipliers[unit])

    @classmethod
    def _context_text(cls, link: Any) -> str:
        parent = getattr(link, "parent", None)
        if parent is not None:
            try:
                span = parent.css_first("span")
            except (AttributeError, RuntimeError, TypeError, ValueError) as exc:
                # Avoid exposing source content through exception text or chains.
                logger.debug(
                    "minerva size context unavailable: %s", type(exc).__name__
                )
                span = None
            if span is not None:
                return cls._node_text(span)
            grandparent = getattr(parent, "parent", None)
            if grandparent is not None and str(
                getattr(grandparent, "tag", "")
            ).lower() in {"tr", "li"}:
                return cls._node_text(grandparent)
        return cls._node_text(link)

    @staticmethod
    def _filename_from_link(href: str, label: str) -> str:
        parts = urlsplit(href)
        if parts.path.rstrip("/") == "/rom":
            values = parse_qs(parts.query).get("name") or []
            if values:
                return unquote(posixpath.basename(values[0].rstrip("/")))
            return unquote(label.strip())
        basename = posixpath.basename(parts.path.rstrip("/"))
        if basename:
            return unquote(basename)
        return unquote(label.strip())

    def _is_supported_file(self, name: str) -> bool:
        name_lc = name.lower()
        if name_lc.endswith(_ARCHIVE_SUFFIXES):
            return True
        if self.extensions:
            return any(
                name_lc.endswith("." + ext.lower().lstrip("."))
                for ext in self.extensions
            )
        return any(name_lc.endswith(ext) for ext in _FALLBACK_FILE_SUFFIXES)

    def _list_directory(self, url: str) -> list[_DirectoryEntry]:
        stop = active_stop_event()
        if stop is not None and stop.is_set():
            raise DownloadCancelled("download cancelled")
        body = self._fetch_text(url)
        parser = self._html_parser(body)
        entries: list[_DirectoryEntry] = []
        for link in parser.css("a"):
            href = link.attributes.get("href")
            if not href or href.startswith("?") or href in ("../", "/"):
                continue
            label = self._node_text(link)
            name = self._filename_from_link(href, label)
            if not name or name in {".", ".."}:
                continue
            is_rom_link = urlsplit(href).path.rstrip("/") == "/rom"
            is_dir = href.endswith("/") and not is_rom_link
            if is_rom_link and not parse_qs(urlsplit(href).query).get("name"):
                browse_path = (
                    unquote(urlsplit(url).path).partition("/browse/")[2].lstrip("./")
                )
                if browse_path:
                    separator = "&" if "?" in href else "?"
                    full_path = quote(posixpath.join(browse_path, name), safe="/")
                    href = f"{href}{separator}name={full_path}"
            absolute = self._quote_url(urljoin(url, href))
            if is_dir:
                current_path = urlsplit(url).path.rstrip("/") + "/"
                entry_path = urlsplit(absolute).path.rstrip("/") + "/"
                if entry_path == current_path or not entry_path.startswith(
                    current_path
                ):
                    continue
            size = None if is_dir else self._parse_size(self._context_text(link))
            entries.append(_DirectoryEntry(name, absolute, size=size, is_dir=is_dir))
        return entries

    def list_catalog_files(
        self, base_url: str | None = None, *, include_subdirs: bool = True
    ) -> list[CatalogFile]:
        target_url = base_url if base_url is not None else self._build_index_url()
        if not target_url:
            return []
        return self._list_catalog_files(target_url, include_subdirs=include_subdirs)

    def _list_catalog_files(
        self, root_url: str, *, include_subdirs: bool = True
    ) -> list[CatalogFile]:
        files: list[CatalogFile] = []
        seen_files: set[tuple[str, str]] = set()

        def append_file(entry: _DirectoryEntry) -> None:
            if len(files) >= _MAX_CATALOG_FILES:
                return
            if not self._is_supported_file(entry.name):
                return
            key = (entry.name.casefold(), entry.url)
            if key in seen_files:
                return
            seen_files.add(key)
            files.append(CatalogFile(entry.name, entry.url, entry.size))

        root_entries = self._list_directory(root_url)
        subdirs: list[str] = []
        visited: set[str] = {root_url}
        if include_subdirs:
            for entry in root_entries:
                if (
                    entry.is_dir
                    and entry.url not in visited
                    and len(visited) < _MAX_CATALOG_PAGES
                ):
                    visited.add(entry.url)
                    subdirs.append(entry.url)

        subdir_results: dict[str, list[_DirectoryEntry]] = {}
        if len(subdirs) > 1:
            with ThreadPoolExecutor(max_workers=min(4, len(subdirs))) as pool:
                for subdir_url, entries in zip(
                    subdirs, pool.map(self._list_directory, subdirs)
                ):
                    subdir_results[subdir_url] = entries
        elif len(subdirs) == 1:
            subdir_results[subdirs[0]] = self._list_directory(subdirs[0])

        for entry in root_entries:
            if len(files) >= _MAX_CATALOG_FILES:
                return files
            if entry.is_dir:
                for child in subdir_results.get(entry.url, ()):
                    if len(files) >= _MAX_CATALOG_FILES:
                        return files
                    if child.is_dir:
                        continue
                    append_file(child)
                continue
            append_file(entry)
        return files

    def _catalog_entries_with_roots(
        self, region_priority: list[str] | None = None
    ) -> list[tuple[str, CatalogEntry]]:
        priority = tuple(
            region_priority or Config(roms_root=Path("ROMs")).region_priority
        )
        with self._catalog_lock:
            cached = self._catalog_cache.get(priority)
            if cached is not None:
                return cached

            if not self.minerva_paths:
                return []

            merged: list[tuple[str, CatalogEntry]] = []
            seen_titles: set[str] = set()
            failures: list[SourceUnavailable] = []
            successful_roots = 0
            for index, root in enumerate(self.minerva_paths):
                stop = active_stop_event()
                if stop is not None and stop.is_set():
                    raise DownloadCancelled("download cancelled")
                url = self._build_index_url(root)
                assert url is not None
                try:
                    files = self._list_catalog_files(url)
                except DownloadCancelled:
                    raise
                except SourceUnavailable as exc:
                    failures.append(exc)
                    logger.warning(
                        "minerva collection unavailable (%s): %s", root, exc
                    )
                    continue

                successful_roots += 1
                entries = build_catalog(
                    files,
                    region_priority=list(priority),
                    exclude_keywords=self.exclude_keywords,
                )
                for entry in entries:
                    if index > 0 and len(entry.files) != 1:
                        continue
                    key = entry.title.casefold()
                    if key in seen_titles:
                        continue
                    seen_titles.add(key)
                    entry.source = _SOURCE_NAME
                    merged.append((root, entry))

            if successful_roots == 0 and failures:
                raise failures[0]
            self._catalog_cache[priority] = merged
            self._catalog_index[priority] = {
                entry.title.casefold(): (root, entry) for root, entry in merged
            }
            return merged

    def _catalog_entries(
        self, region_priority: list[str] | None = None
    ) -> list[CatalogEntry]:
        return [
            entry for _root, entry in self._catalog_entries_with_roots(region_priority)
        ]

    def get_entry(
        self, title: str, region_priority: list[str] | None = None
    ) -> CatalogEntry | None:
        resolved = self.get_entry_with_root(title, region_priority)
        return resolved[1] if resolved is not None else None

    def get_entry_with_root(
        self, title: str, region_priority: list[str] | None = None
    ) -> tuple[str, CatalogEntry] | None:
        priority = tuple(
            region_priority or Config(roms_root=Path("ROMs")).region_priority
        )
        self._catalog_entries_with_roots(list(priority))
        with self._catalog_lock:
            index = self._catalog_index.get(priority)
        if index is not None:
            return index.get(title.casefold())
        title_lc = title.casefold()
        for root, entry in self._catalog_entries_with_roots(list(priority)):
            if entry.title.casefold() == title_lc:
                return root, entry
        return None

    def find_url_for_game(
        self,
        title: str,
        region_priority: list[str] | None = None,
    ) -> DownloadCandidate | None:
        resolved = self.get_entry_with_root(title, region_priority)
        if resolved is None:
            return None
        root, entry = resolved
        if not entry.files:
            return None
        catalog_file = entry.files[0]
        # MiNERVA's /rom endpoint is an information page; its documented
        # payload delivery is torrent-only, so it is browse metadata, not HTTP.
        if urlsplit(catalog_file.url).path.rstrip("/") == "/rom":
            return None
        return DownloadCandidate(
            url=catalog_file.url,
            filename=catalog_file.filename,
            source=_SOURCE_NAME,
            expected_size=catalog_file.size,
            extra={
                "minerva_path": root,
                "catalog_title": entry.title,
                "catalog_region": entry.region,
                "catalog_files": [
                    {"filename": file.filename, "url": file.url, "size": file.size}
                    for file in entry.files
                ],
            },
        )

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]:
        entries = self._catalog_entries(region_priority)
        titles = [entry.title for entry in entries]
        if limit is None or limit <= 0:
            return titles
        return titles[:limit]

    @staticmethod
    def _safe_dest_path(dest_dir: Path, raw_name: str) -> Path:
        return safe_dest_path(dest_dir, raw_name, source_name=_SOURCE_NAME)

    def download(
        self,
        candidate: DownloadCandidate,
        dest_dir: Path,
        *,
        event_bus: EventBus | None = None,
    ) -> Path:
        return download_catalog_files(
            candidate,
            dest_dir,
            source_name=self.name,
            default_url=candidate.url,
            event_bus=event_bus,
            timeout=self.timeout,
        )
