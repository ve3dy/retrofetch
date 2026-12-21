from __future__ import annotations

import threading
from pathlib import Path
from typing import Any

import httpx

from retrofetch.catalog import CatalogEntry, CatalogFile, build_catalog
from retrofetch.config import Config
from retrofetch.events import EventBus
from retrofetch.sources import DownloadCandidate, SourceUnavailable
from retrofetch.sources._http_helpers import (
    PooledHttpMixin,
    coerce_size,
    download_catalog_files,
    quote_archive_filename,
    quote_archive_identifier,
    safe_dest_path,
)

_SOURCE_NAME = "archive_org"
_ARTIFACT_SUFFIXES = (
    "_files.xml",
    "_meta.sqlite",
    "_meta.xml",
    "_reviews.xml",
    ".torrent",
    ".sqlite",
    ".xml",
    ".json",
    ".txt",
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    ".pdf",
)
_MAX_METADATA_FILES = 20_000


class ArchiveOrgSource(PooledHttpMixin):
    name = _SOURCE_NAME

    def __init__(
        self,
        console_entry: dict[str, Any],
        *,
        metadata_base_url: str = "https://archive.org/metadata/",
        download_base_url: str = "https://archive.org/download/",
        timeout: float = 60.0,
    ):
        self._init_http_pool()
        self.console_entry = console_entry
        self.identifier = console_entry.get("archive_org_identifier")
        self.extensions = tuple(console_entry.get("extensions") or [])
        self.exclude_keywords = list(
            console_entry.get("exclude_keywords")
            or Config(roms_root=Path("ROMs")).exclude_keywords
        )
        self.metadata_base_url = metadata_base_url.rstrip("/") + "/"
        self.download_base_url = download_base_url.rstrip("/") + "/"
        self.timeout = timeout
        self._catalog_cache: dict[tuple[str, ...], list[CatalogEntry]] = {}
        self._catalog_index: dict[tuple[str, ...], dict[str, CatalogEntry]] = {}
        self._file_metadata: dict[str, dict[str, Any]] = {}
        self._catalog_lock = threading.Lock()

    def bind_shared_cache(self, shared: dict[Any, Any]) -> None:
        key = (
            self.metadata_base_url,
            self.download_base_url,
            self.identifier,
            tuple(self.exclude_keywords),
        )
        bucket = shared.setdefault(
            ("archive_org", key),
            {"cache": {}, "index": {}, "meta": {}, "lock": threading.Lock()},
        )
        self._catalog_cache = bucket["cache"]
        self._catalog_index = bucket["index"]
        self._file_metadata = bucket["meta"]
        self._catalog_lock = bucket["lock"]

    @staticmethod
    def _coerce_size(value: Any) -> int | None:
        return coerce_size(value)

    @staticmethod
    def _quote_identifier(identifier: str) -> str:
        return quote_archive_identifier(identifier)

    @staticmethod
    def _quote_filename(filename: str) -> str:
        return quote_archive_filename(filename)

    def _metadata_url(self) -> str | None:
        if not self.identifier:
            return None
        return self.metadata_base_url + self._quote_identifier(str(self.identifier))

    def _download_url(self, filename: str) -> str:
        identifier = str(self.identifier)
        return (
            self.download_base_url
            + self._quote_identifier(identifier)
            + "/"
            + self._quote_filename(filename)
        )

    def _fetch_metadata(self) -> dict[str, Any]:
        url = self._metadata_url()
        if url is None:
            return {}
        try:
            with self._borrow_client(httpx_module=httpx) as client:
                resp = client.get(url)
        except httpx.HTTPError as exc:
            raise SourceUnavailable(
                f"archive.org metadata unreachable ({type(exc).__name__})"
            ) from exc
        if resp.status_code == 404:
            return {}
        if resp.status_code != 200:
            raise SourceUnavailable(
                f"archive.org metadata HTTP {resp.status_code}",
                retryable=resp.status_code in (408, 429) or resp.status_code >= 500,
            )
        try:
            payload = resp.json()
        except ValueError as exc:
            raise SourceUnavailable(
                "archive.org metadata returned invalid JSON", retryable=False
            ) from exc
        return payload if isinstance(payload, dict) else {}

    def _is_catalog_file(self, name: str) -> bool:
        name_lc = name.lower()
        if not name or name_lc.endswith(_ARTIFACT_SUFFIXES):
            return False
        if name_lc.startswith("__ia_thumb"):
            return False
        if self.extensions:
            return any(
                name_lc.endswith("." + ext.lower().lstrip("."))
                for ext in self.extensions
            )
        return "." in Path(name).name

    def _catalog_files(self) -> list[CatalogFile]:
        if not self.identifier:
            return []
        metadata = self._fetch_metadata()
        raw_files = metadata.get("files", [])
        if not isinstance(raw_files, list):
            return []
        files: list[CatalogFile] = []
        updated_meta: dict[str, dict[str, Any]] = {}
        for raw in raw_files:
            if len(files) >= _MAX_METADATA_FILES:
                break
            if not isinstance(raw, dict):
                continue
            name = raw.get("name")
            if not isinstance(name, str) or not self._is_catalog_file(name):
                continue
            size = self._coerce_size(raw.get("size"))
            files.append(CatalogFile(name, self._download_url(name), size))
            updated_meta[name] = dict(raw)
        self._file_metadata.update(updated_meta)
        return files

    def _catalog_entries(
        self, region_priority: list[str] | None = None
    ) -> list[CatalogEntry]:
        priority = tuple(
            region_priority or Config(roms_root=Path("ROMs")).region_priority
        )
        with self._catalog_lock:
            cached = self._catalog_cache.get(priority)
            if cached is not None:
                return cached
            entries = build_catalog(
                self._catalog_files(),
                region_priority=list(priority),
                exclude_keywords=self.exclude_keywords,
            )
            for entry in entries:
                entry.source = _SOURCE_NAME
            self._catalog_cache[priority] = entries
            self._catalog_index[priority] = {
                entry.title.casefold(): entry for entry in entries
            }
            return entries

    def get_entry(
        self, title: str, region_priority: list[str] | None = None
    ) -> CatalogEntry | None:
        priority = tuple(
            region_priority or Config(roms_root=Path("ROMs")).region_priority
        )
        self._catalog_entries(list(priority))
        with self._catalog_lock:
            return self._catalog_index[priority].get(title.casefold())

    def find_url_for_game(
        self, title: str, region_priority: list[str] | None = None
    ) -> DownloadCandidate | None:
        entry = self.get_entry(title, region_priority)
        if entry is None or not entry.files:
            return None
        catalog_file = entry.files[0]
        with self._catalog_lock:
            metadata = dict(self._file_metadata.get(catalog_file.filename, {}))
        sha1 = metadata.get("sha1") or None
        crc32 = metadata.get("crc32") or None
        return DownloadCandidate(
            url=catalog_file.url,
            filename=catalog_file.filename,
            source=_SOURCE_NAME,
            expected_size=catalog_file.size,
            expected_sha1=str(sha1) if sha1 else None,
            expected_crc32=str(crc32) if crc32 else None,
            extra={
                "identifier": self.identifier,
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
        titles = [entry.title for entry in self._catalog_entries(region_priority)]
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
        identifier = (candidate.extra or {}).get("identifier", self.identifier)
        if not identifier:
            raise SourceUnavailable("archive.org candidate missing identifier")
        return download_catalog_files(
            candidate,
            dest_dir,
            source_name=self.name,
            default_url=candidate.url,
            event_bus=event_bus,
            timeout=self.timeout,
        )
