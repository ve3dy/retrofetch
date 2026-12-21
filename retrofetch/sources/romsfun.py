from __future__ import annotations

import html
import logging
import posixpath
import re
import threading
from pathlib import Path
from typing import Any
from urllib.parse import quote, unquote, urljoin, urlsplit

from retrofetch.downloader import stream_http_download
from retrofetch.events import EventBus
from retrofetch.http import active_stop_event
from retrofetch.sanitize import sanitize_filename
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._cloudflare_base import (
    CloudflareBlocked,
    health,
    is_cloudflare_challenge,
    is_dead,
)
from retrofetch.sources._http_helpers import CloudscraperSessionMixin, safe_dest_path

_log = logging.getLogger(__name__)

_SOURCE_NAME = "romsfun"
_BASE_URL = "https://romsfun.com/roms/"


class RomsfunSource(CloudscraperSessionMixin):
    name = _SOURCE_NAME

    def __init__(self, console_entry: dict[str, Any], base_url: str = _BASE_URL):
        self._init_scraper_pool()
        self.console_entry = console_entry
        self.slug = console_entry.get("romsfun_slug")
        self.extensions = tuple(console_entry.get("extensions") or [])
        self.base_url = base_url.rstrip("/") + "/"
        self._index_cache: dict[str, str] = {}
        self._index_lock = threading.Lock()

    def bind_shared_cache(self, caches: dict[Any, Any]) -> None:
        key = (self.name, self.base_url, self.slug)
        bucket = caches.setdefault(key, {"index": {}, "lock": threading.Lock()})
        self._index_cache = bucket["index"]
        self._index_lock = bucket["lock"]

    def _get(self, url: str) -> str:
        stop = active_stop_event()
        if stop is not None and stop.is_set():
            raise DownloadCancelled("download cancelled")
        if is_dead(self.name):
            raise SourceUnavailable(f"{self.name} marked dead for session")
        scraper = self._scraper_session()
        try:
            resp = scraper.get(url, timeout=30)
        except Exception as exc:
            health(self.name).record_failure()
            raise SourceUnavailable(
                f"{self.name} request failed ({type(exc).__name__})"
            ) from exc
        if resp.status_code in (403, 503) or is_cloudflare_challenge(resp.text):
            health(self.name).record_failure()
            raise CloudflareBlocked(
                f"{self.name} Cloudflare challenge ({resp.status_code})"
            )
        if resp.status_code != 200:
            health(self.name).record_failure()
            raise SourceUnavailable(
                f"{self.name} HTTP {resp.status_code}",
                retryable=resp.status_code in (408, 429) or resp.status_code >= 500,
            )
        health(self.name).record_success()
        return resp.text

    def find_url_for_game(
        self,
        title: str,
        region_priority: list[str] | None = None,
    ) -> DownloadCandidate | None:
        if not self.slug:
            return None
        target_norm = re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")
        if not target_norm:
            return None
        slug_str = str(self.slug)
        index_url = urljoin(self.base_url, f"{quote(slug_str, safe='')}/")
        with self._index_lock:
            body = self._index_cache.get(index_url)
        if body is None:
            try:
                body = self._get(index_url)
            except DownloadCancelled:
                raise
            except CloudflareBlocked as exc:
                _log.warning("%s cloudflare-blocked: %s", self.name, exc)
                return None
            except SourceUnavailable as exc:
                _log.warning("%s unavailable: %s", self.name, exc)
                return None
            with self._index_lock:
                self._index_cache[index_url] = body
        slug_re = re.escape(slug_str)
        pattern = re.compile(
            rf"<a[^>]+href=\"([^\"]*/{slug_re}/[^\"]*{re.escape(target_norm)}[^\"]*)\"",
            re.IGNORECASE,
        )
        matches = pattern.findall(body)
        if not matches:
            return None
        game_url = urljoin(index_url, matches[0])
        try:
            game_body = self._get(game_url)
        except DownloadCancelled:
            raise
        except (CloudflareBlocked, SourceUnavailable):
            return None
        dl_match = re.search(
            r"href=\"([^\"]*download[^\"]*)\"[^>]*>[^<]*(?:Download|Get ROM)",
            game_body,
            re.IGNORECASE,
        )
        if not dl_match:
            return None
        download_url = urljoin(game_url, dl_match.group(1))
        default_ext = self.extensions[0] if self.extensions else ""
        url_basename = unquote(
            posixpath.basename(urlsplit(download_url).path.rstrip("/"))
        )
        filename = sanitize_filename(url_basename or f"{target_norm}{default_ext}")
        return DownloadCandidate(
            url=download_url,
            filename=filename,
            source=self.name,
            extra={"game_page": game_url},
        )

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]:
        if not self.slug:
            return []
        slug_str = str(self.slug)
        index_url = urljoin(self.base_url, f"{quote(slug_str, safe='')}/")
        body = self._get(index_url)
        slug_re = re.escape(slug_str)
        link_pattern = re.compile(
            rf"<a[^>]+href=\"([^\"]*/{slug_re}/([^\"/]+))\"[^>]*>([^<]+)</a>",
            re.IGNORECASE,
        )
        titles: list[str] = []
        seen: set[str] = set()
        for match in link_pattern.finditer(body):
            title = html.unescape(match.group(3)).strip()
            if not title or title.lower() in seen:
                continue
            seen.add(title.lower())
            titles.append(title)
            if limit > 0 and len(titles) >= limit:
                break
        return titles

    def download(
        self,
        candidate: DownloadCandidate,
        dest_dir: Path,
        *,
        event_bus: EventBus | None = None,
    ) -> Path:
        if is_dead(self.name):
            raise SourceUnavailable(f"{self.name} marked dead for session")
        dest_dir = Path(dest_dir)
        dest_dir.mkdir(parents=True, exist_ok=True)
        final = safe_dest_path(dest_dir, candidate.filename, source_name=self.name)
        try:
            result = stream_http_download(
                candidate.url,
                final,
                event_bus=event_bus,
                event_game=candidate.filename,
                timeout=60.0,
                source_name=self.name,
                expected_size=candidate.expected_size,
            )
        except DownloadCancelled:
            raise
        except SourceUnavailable:
            health(self.name).record_failure()
            raise
        except Exception as exc:
            health(self.name).record_failure()
            raise SourceUnavailable(
                f"{self.name} download failed ({type(exc).__name__})"
            ) from exc
        health(self.name).record_success()
        return result.path
