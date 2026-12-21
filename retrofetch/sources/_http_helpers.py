from __future__ import annotations

import contextlib
import logging
import threading
from collections.abc import Generator
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import quote

if TYPE_CHECKING:
    from typing import Self

import httpx

from retrofetch.downloader import stream_http_download
from retrofetch.events import EventBus
from retrofetch.http import USER_AGENT, active_http_client, create_http_client
from retrofetch.sanitize import sanitize_filename
from retrofetch.sources import DownloadCandidate, SourceUnavailable
from retrofetch.sources._cloudflare_base import make_scraper

_log = logging.getLogger(__name__)
_ORIGINAL_HTTPX_CLIENT = httpx.Client


class PooledHttpMixin:
    """Shared lazy httpx.Client lifecycle with test monkeypatch compatibility."""

    timeout: float = 60.0
    _http_headers: dict[str, str] | None = None
    _http_follow_redirects: bool = True

    def _init_http_pool(self) -> None:
        self._client_lock = threading.Lock()
        self._client: httpx.Client | None = None

    def _ensure_pool_attrs(self) -> threading.Lock:
        lock = getattr(self, "_client_lock", None)
        if lock is None:
            lock = threading.Lock()
            self._client_lock = lock
        if not hasattr(self, "_client"):
            self._client = None
        return lock

    def _get_client(self, *, httpx_module: Any = None) -> httpx.Client | None:
        """Return a reusable pooled client, or None if httpx.Client is monkeypatched."""
        mod = httpx if httpx_module is None else httpx_module
        if mod.Client is not _ORIGINAL_HTTPX_CLIENT:
            return None
        if self._http_headers is None and self._http_follow_redirects:
            active = active_http_client()
            if active is not None:
                return active
        lock = self._ensure_pool_attrs()
        with lock:
            if self._client is None:
                if self._http_headers is None and self._http_follow_redirects:
                    self._client = create_http_client(timeout=self.timeout)
                else:
                    headers = {"User-Agent": USER_AGENT, **(self._http_headers or {})}
                    self._client = httpx.Client(
                        timeout=self.timeout,
                        follow_redirects=self._http_follow_redirects,
                        headers=headers,
                    )
            return self._client

    @contextlib.contextmanager
    def _borrow_client(
        self, *, httpx_module: Any = None
    ) -> Generator[httpx.Client, None, None]:
        """Yield a pooled client when unpatched, else a fresh temporary client."""
        pooled = self._get_client(httpx_module=httpx_module)
        if pooled is not None:
            yield pooled
            return
        mod = httpx if httpx_module is None else httpx_module
        kwargs: dict[str, Any] = {
            "timeout": self.timeout,
            "follow_redirects": self._http_follow_redirects,
        }
        if self._http_headers:
            kwargs["headers"] = {"User-Agent": USER_AGENT, **self._http_headers}
        with mod.Client(**kwargs) as client:
            yield client

    def close(self) -> None:
        lock = self._ensure_pool_attrs()
        with lock:
            client = self._client
            self._client = None
        if client is not None:
            try:
                client.close()
            except OSError:
                pass

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


class CloudscraperSessionMixin:
    """Shared thread-safe lazy cloudscraper session lifecycle."""

    name: str

    def _init_scraper_pool(self) -> None:
        self._scraper_lock = threading.Lock()
        self._scraper: Any | None = None

    def _ensure_scraper_attrs(self) -> threading.Lock:
        lock = getattr(self, "_scraper_lock", None)
        if lock is None:
            lock = threading.Lock()
            self._scraper_lock = lock
        if not hasattr(self, "_scraper"):
            self._scraper = None
        return lock

    def _scraper_session(self) -> Any:
        lock = self._ensure_scraper_attrs()
        with lock:
            if self._scraper is None:
                self._scraper = make_scraper()
            return self._scraper

    def close(self) -> None:
        lock = self._ensure_scraper_attrs()
        with lock:
            scraper = self._scraper
            self._scraper = None
        if scraper is not None:
            close_fn = getattr(scraper, "close", None)
            if callable(close_fn):
                try:
                    close_fn()
                except OSError as exc:
                    _log.debug(
                        "failed to close %s scraper (%s)",
                        getattr(self, "name", "scraper"),
                        type(exc).__name__,
                    )

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


def coerce_size(value: Any) -> int | None:
    if value is None:
        return None
    try:
        return int(str(value))
    except ValueError:
        return None


def quote_archive_identifier(identifier: str) -> str:
    return quote(identifier, safe="")


def quote_archive_filename(name: str) -> str:
    return "/".join(quote(part, safe="") for part in name.split("/"))


def safe_dest_path(
    dest_dir: Path, filename: str, *, source_name: str = "http"
) -> Path:
    base = Path(filename.replace("\\", "/")).name
    safe = sanitize_filename(base, str(dest_dir))
    target = (dest_dir / safe).resolve(strict=False)
    root = dest_dir.resolve(strict=False)
    if not target.is_relative_to(root):
        raise SourceUnavailable(
            f"{source_name} unsafe download filename", retryable=False
        )
    return dest_dir / safe


def download_catalog_files(
    candidate: DownloadCandidate,
    dest_dir: Path,
    *,
    source_name: str,
    default_url: str,
    event_bus: EventBus | None = None,
    timeout: float = 60.0,
) -> Path:
    dest_dir = Path(dest_dir)
    dest_dir.mkdir(parents=True, exist_ok=True)
    catalog_files = (candidate.extra or {}).get("catalog_files")
    if isinstance(catalog_files, list) and catalog_files:
        first_path: Path | None = None
        seen: set[str] = set()
        for raw_file in catalog_files:
            if not isinstance(raw_file, dict):
                continue
            url = raw_file.get("url")
            filename = raw_file.get("filename")
            size = raw_file.get("size")
            if not isinstance(url, str) or not isinstance(filename, str):
                continue
            if filename in seen:
                continue
            seen.add(filename)
            result = stream_http_download(
                url,
                safe_dest_path(dest_dir, filename, source_name=source_name),
                event_bus=event_bus,
                event_game=filename,
                timeout=timeout,
                source_name=source_name,
                expected_size=size if isinstance(size, int) else None,
            )
            if first_path is None:
                first_path = result.path
        if first_path is not None:
            return first_path

    final = safe_dest_path(dest_dir, candidate.filename, source_name=source_name)
    result = stream_http_download(
        default_url,
        final,
        event_bus=event_bus,
        event_game=candidate.filename,
        timeout=timeout,
        source_name=source_name,
        expected_size=candidate.expected_size,
    )
    return result.path
