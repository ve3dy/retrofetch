"""Public Telegram channel feed adapter (GAMESNintendoSWITCH)."""

from __future__ import annotations

import html
import re
import threading
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

from selectolax.lexbor import LexborHTMLParser as HTMLParser
from selectolax.lexbor import LexborNode

from retrofetch.http import active_stop_event
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._host_resolvers import (
    BUZZHEAVIER_HOSTS,
    MEDIAFIRE_HOSTS,
    checked_url,
    clean_title,
    filename_matches_title,
    host_matches,
    resolve_mediafire,
    title_key,
    validate_candidate_filename,
)
from retrofetch.sources._switch_archive import SwitchArchiveSource

_RESOLVABLE_HOSTS = frozenset(
    {
        "mediafire.com",
        "www.mediafire.com",
        "buzzheavier.com",
        "www.buzzheavier.com",
        "bzzhr.to",
    }
)
_BR_SPLIT = re.compile(r"<br\s*/?>", re.IGNORECASE)
_HTML_TAG = re.compile(r"<[^>]+>")
_URL_RE = re.compile(r"https?://\S+")
_DOWNLOAD_OR_LINK = re.compile(r"\b(?:download|link)\b", re.IGNORECASE)
_DOWNLOAD_PREFIX = re.compile(r"\b(?:link\s*)?download\b\s*:?", re.IGNORECASE)
_DECORATIVE_CHARS = re.compile(r"[📥⬇️➥▶️🔥⭐️|]+")
_LINK_WORDS = re.compile(r"\b(?:link|downloads?)\b", re.IGNORECASE)
_POST_ID_RE = re.compile(r"/(\d+)$")
_PROMO = re.compile(
    r"(?:youtu\.be|youtube\.com|teste\s+eden|sudachi|playlist)",
    re.IGNORECASE,
)
_UPDATE_LABEL = re.compile(
    r"\b(?:update|dlc|patch|save|fix|part\s*\d+|apk|android)\b", re.IGNORECASE
)
_TRAILING_VERSION = re.compile(r"\s+v?\d+(?:\.\d+){1,3}$", re.IGNORECASE)
_LINK_LABEL = re.compile(
    r"^(?:link|download|here|click|mirror|get(?:\s+file)?|tap\s+here|"
    r"\d+(?:\.\d+)?\s*(?:gb|mb|kb)|[\d\s.,()\[\]]+)$",
    re.IGNORECASE,
)


@dataclass
class _FeedState:
    cache: dict[str, tuple[str, str]]
    titles: list[str]
    before: int | None = None
    pages_loaded: int = 0
    exhausted: bool = False


class TelegramChannelSource(SwitchArchiveSource):
    name = "telegram"
    base_url = "https://t.me/s/GAMESNintendoSWITCH"
    consoles = ("switch",)
    allowed_hosts = (
        "t.me",
        "mediafire.com",
        "buzzheavier.com",
        "bzzhr.to",
    )
    max_pages = 8

    def __init__(self, console_entry: dict[str, object], base_url: str | None = None):
        super().__init__(console_entry, base_url)
        self._feed = _FeedState(cache={}, titles=[])
        self._feed_lock = threading.Lock()
        self._fetch_lock = threading.Lock()

    def bind_shared_cache(self, shared: dict[Any, Any]) -> None:
        bucket = shared.setdefault(
            ("telegram", self.base_url),
            {
                "feed": _FeedState(cache={}, titles=[]),
                "lock": threading.Lock(),
                "fetch_lock": threading.Lock(),
            },
        )
        self._feed = bucket["feed"]
        self._feed_lock = bucket["lock"]
        self._fetch_lock = bucket.setdefault("fetch_lock", threading.Lock())

    def _feed_url(self) -> str:
        base = self.base_url.rstrip("/")
        if self._feed.before is None:
            return base
        return f"{base}?before={self._feed.before}"

    @staticmethod
    def _lines(fragment: str) -> list[tuple[str, list[str]]]:
        lines: list[tuple[str, list[str]]] = []
        for raw in _BR_SPLIT.split(fragment):
            if not raw.strip():
                continue
            plain = html.unescape(_HTML_TAG.sub("", raw))
            text = " ".join(plain.split())
            if "href" in raw.lower():
                hrefs = [
                    (anchor.attributes.get("href") or "").strip()
                    for anchor in HTMLParser(raw).css("a[href]")
                ]
            else:
                hrefs = []
            lines.append((text, hrefs))
        return lines

    @staticmethod
    def _supported_host(url: str) -> bool:
        try:
            parts = urlsplit(url.strip())
        except ValueError:
            return False
        return (
            parts.scheme == "https"
            and (parts.hostname or "").lower() in _RESOLVABLE_HOSTS
        )

    def _parse_message(self, node: LexborNode) -> tuple[str, str] | None:
        text_node = node.css_first(".tgme_widget_message_text")
        if text_node is None:
            return None
        lines = self._lines(text_node.html or "")
        if not lines:
            return None
        base_index = -1
        base_url = ""
        for index, (text, hrefs) in enumerate(lines):
            if not hrefs:
                continue
            label = _URL_RE.sub(" ", text)
            if not _DOWNLOAD_OR_LINK.search(label) or _UPDATE_LABEL.search(label):
                continue
            for href in hrefs:
                if self._supported_host(href):
                    base_index = index
                    base_url = href
                    break
            if base_index >= 0:
                break
        if base_index < 0:
            return None
        title = self._title_for(lines, base_index)
        if not title:
            return None
        return title, base_url

    def _title_for(self, lines: list[tuple[str, list[str]]], base_index: int) -> str:
        base_text = lines[base_index][0]
        candidate = _URL_RE.sub(" ", base_text)
        candidate = _DOWNLOAD_PREFIX.sub(" ", candidate)
        candidate = _DECORATIVE_CHARS.sub(" ", candidate)
        candidate = " ".join(candidate.split()).strip(" :-–—")
        if _LINK_LABEL.fullmatch(candidate):
            candidate = ""
        if not candidate:
            for text, _hrefs in reversed(lines[:base_index]):
                if not text or _PROMO.search(text):
                    continue
                stripped = _DECORATIVE_CHARS.sub(" ", _URL_RE.sub(" ", text))
                words = " ".join(_LINK_WORDS.sub(" ", stripped).split()).strip(" :-–—")
                if not words or _LINK_LABEL.fullmatch(words) or _UPDATE_LABEL.search(words):
                    continue
                candidate = words
                break
        candidate = clean_title(_TRAILING_VERSION.sub("", candidate).strip())
        if not candidate or _PROMO.search(candidate):
            return ""
        return candidate

    def _collect_more(self) -> bool:
        stop = active_stop_event()
        if stop is not None and stop.is_set():
            raise DownloadCancelled("download cancelled")
        with self._feed_lock:
            feed = self._feed
            if feed.exhausted or feed.pages_loaded >= self.max_pages:
                return False
            url = self._feed_url()
        tree = HTMLParser(self._get(url))
        ids: list[int] = []
        entries: list[tuple[str, str]] = []
        for node in tree.css(".tgme_widget_message"):
            post = node.attributes.get("data-post") or ""
            match = _POST_ID_RE.search(post)
            if match:
                ids.append(int(match.group(1)))
            parsed = self._parse_message(node)
            if parsed is not None:
                entries.append(parsed)
        with self._feed_lock:
            feed = self._feed
            if not ids:
                feed.exhausted = True
                return False
            feed.pages_loaded += 1
            next_before = min(ids)
            if feed.before is not None and next_before >= feed.before:
                feed.exhausted = True
                return False
            feed.before = next_before
            for title, entry_url in reversed(entries):
                key = title_key(title)
                if key and key not in feed.cache:
                    feed.cache[key] = (title, entry_url)
                    feed.titles.append(title)
        return True

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]:
        if not self.enabled:
            return []
        with self._feed_lock:
            feed = self._feed
            if (
                feed.exhausted
                or feed.pages_loaded >= self.max_pages
                or (limit > 0 and len(feed.titles) >= limit)
            ):
                titles = list(feed.titles)
                return titles if limit <= 0 else titles[:limit]
        stop = active_stop_event()
        with self._fetch_lock:
            while True:
                if stop is not None and stop.is_set():
                    raise DownloadCancelled("download cancelled")
                with self._feed_lock:
                    feed = self._feed
                    if (
                        feed.pages_loaded >= self.max_pages
                        or feed.exhausted
                        or (limit > 0 and len(feed.titles) >= limit)
                    ):
                        titles = list(feed.titles)
                        break
                if not self._collect_more():
                    with self._feed_lock:
                        titles = list(self._feed.titles)
                    break
        return titles if limit <= 0 else titles[:limit]

    def find_url_for_game(
        self, title: str, region_priority: list[str] | None = None
    ) -> DownloadCandidate | None:
        key = title_key(title)
        if not self.enabled or not key:
            return None
        with self._feed_lock:
            entry = self._feed.cache.get(key)
        if entry is None:
            stop = active_stop_event()
            with self._fetch_lock:
                while True:
                    if stop is not None and stop.is_set():
                        raise DownloadCancelled("download cancelled")
                    with self._feed_lock:
                        feed = self._feed
                        entry = feed.cache.get(key)
                        if (
                            entry is not None
                            or feed.pages_loaded >= self.max_pages
                            or feed.exhausted
                        ):
                            break
                    if not self._collect_more():
                        with self._feed_lock:
                            entry = self._feed.cache.get(key)
                        break
        if entry is None:
            return None
        resolved_title, url = entry
        return self._resolve_link(url, resolved_title)

    def _resolve_link(self, url: str, target: str) -> DownloadCandidate:
        safe = checked_url(url, self.allowed_hosts)
        host = (urlsplit(safe).hostname or "").lower()
        if host_matches(host, MEDIAFIRE_HOSTS):
            return self._mediafire(safe, target)
        if host_matches(host, BUZZHEAVIER_HOSTS):
            return self._buzzheavier(safe, target)
        raise SourceUnavailable(f"Telegram link host is unsupported: {host}")

    def _mediafire(self, page_url: str, _target: str) -> DownloadCandidate:
        return resolve_mediafire(
            self._request,
            self._get,
            page_url=page_url,
            source_name=self.name,
        )

    def _buzzheavier(self, host_page: str, target: str) -> DownloadCandidate:
        def check(filename: str) -> None:
            validate_candidate_filename(filename)
            if not filename_matches_title(filename, target):
                raise SourceUnavailable(
                    "Buzzheavier file does not match the selected game"
                )

        return self._resolve_buzzheavier(host_page, host_page, check)
