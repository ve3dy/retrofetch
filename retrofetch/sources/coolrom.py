from __future__ import annotations

import html
import logging
import re
from pathlib import Path
from typing import Any
from urllib.parse import quote

from retrofetch.events import EventBus
from retrofetch.http import active_stop_event
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._cloudflare_base import (
    CloudflareBlocked,
    health,
    is_cloudflare_challenge,
    is_dead,
)
from retrofetch.sources._http_helpers import CloudscraperSessionMixin

_log = logging.getLogger(__name__)

_SOURCE_NAME = "coolrom"
_BASE_URL = "https://coolrom.com.au"


class CoolROMSource(CloudscraperSessionMixin):
    """Catalog-only adapter.

    CoolROM can intermittently return Cloudflare challenge pages. When that
    happens, list_popular records a failure and returns an empty result so the
    ranker can keep falling back.
    """

    name = _SOURCE_NAME

    def __init__(self, console_entry: dict[str, Any]):
        self._init_scraper_pool()
        self.console_entry = console_entry
        self.slug = console_entry.get("coolrom_slug")
        self.extensions = tuple(console_entry.get("extensions") or [])

    def _get(self, path: str, *, allow_missing: bool = False) -> str | None:
        stop = active_stop_event()
        if stop is not None and stop.is_set():
            raise DownloadCancelled("download cancelled")
        if is_dead(self.name):
            return None
        url = f"{_BASE_URL}{path}"
        try:
            resp = self._scraper_session().get(url, timeout=30, allow_redirects=False)
        except Exception as exc:
            health(self.name).record_failure()
            raise SourceUnavailable(
                f"{self.name} request failed ({type(exc).__name__})"
            ) from exc
        if resp.status_code in (301, 302, 303, 307, 308):
            location = resp.headers.get("Location", "")
            if allow_missing and "removed.php" in location.lower():
                return None
            health(self.name).record_failure()
            raise SourceUnavailable(f"{self.name} unexpected redirect ({resp.status_code})")
        if resp.status_code in (403, 503) or is_cloudflare_challenge(resp.text):
            health(self.name).record_failure()
            raise CloudflareBlocked(f"{self.name} challenge ({resp.status_code})")
        if resp.status_code == 404 and allow_missing:
            return None
        if resp.status_code != 200:
            health(self.name).record_failure()
            raise SourceUnavailable(
                f"{self.name} HTTP {resp.status_code}",
                retryable=resp.status_code in (408, 429) or resp.status_code >= 500,
            )
        health(self.name).record_success()
        return resp.text

    def _extract_titles(self, body: str) -> list[str]:
        slug = re.escape(str(self.slug or ""))
        section_match = re.search(
            r'Top 25 .*? ROMs</b></font></center><br>(.*?)(?:</font>\s*</td></tr></table>|<br>\s*</font>\s*</td></tr></table>)',
            body,
            re.IGNORECASE | re.DOTALL,
        )
        section = section_match.group(1) if section_match else body
        title_pattern = re.compile(
            rf'<a href="/roms/{slug}/\d+/[^"]+"[^>]*title="([^"]+)"',
            re.IGNORECASE,
        )
        titles: list[str] = []
        seen: set[str] = set()
        for raw_title in title_pattern.findall(section):
            title = html.unescape(raw_title).strip()
            key = title.lower()
            if not title or key in seen:
                continue
            seen.add(key)
            titles.append(title)
        return titles

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]:
        if not self.slug:
            return []
        quoted_slug = quote(str(self.slug), safe="")
        try:
            body = self._get(f"/roms/{quoted_slug}/", allow_missing=True)
        except CloudflareBlocked as exc:
            _log.warning("%s cloudflare-blocked: %s", self.name, exc)
            return []
        if body is None:
            return []
        titles = self._extract_titles(body)
        if limit is None or limit <= 0:
            return titles
        return titles[:limit]

    def find_url_for_game(
        self, title: str, region_priority: list[str] | None = None
    ) -> DownloadCandidate | None:
        return None

    def download(
        self,
        candidate: DownloadCandidate,
        dest_dir: Path,
        *,
        event_bus: EventBus | None = None,
    ) -> Path:
        raise SourceUnavailable(
            "coolrom download not implemented in catalog-only adapter",
            retryable=False,
        )
