from __future__ import annotations

import re
import time
from collections.abc import Iterator
from urllib.parse import parse_qs, unquote, urlencode, urljoin, urlsplit

from selectolax.lexbor import LexborHTMLParser as HTMLParser

from retrofetch.http import active_stop_event
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._host_resolvers import (
    BUZZHEAVIER_HOSTS,
    FILEKEEPER_HOSTS,
    checked_url,
    clean_title,
    filename_matches_title,
    host_matches,
    resolve_filekeeper,
    title_key,
    validate_candidate_filename,
)
from retrofetch.sources._switch_archive import SwitchArchiveSource

_POSTS = ".grid-posts > li.post-item"
_CATEGORIES = {
    "switch": "/category/switch-games-1/",
    "switch2": "/category/switch-2/",
    "ps5": "/category/playstation-5/",
}
_PLATFORM_TITLES = {
    "switch": re.compile(r"\bSwitch\b(?!\s*2)", re.IGNORECASE),
    "switch2": re.compile(r"\bSwitch\s*2\b", re.IGNORECASE),
    "ps5": re.compile(r"\bPS5\b", re.IGNORECASE),
    "xboxseriesx": re.compile(r"\bXbox\b", re.IGNORECASE),
}
_OTHER_PLATFORMS = re.compile(r"\b(?:Switch\s*2|PS[45]|Xbox)\b", re.IGNORECASE)
_EXCLUDED_TITLE = re.compile(r"\b(?:demo|emulator)\b", re.IGNORECASE)
_DEMO_TITLE = re.compile(r"\bdemo\b", re.IGNORECASE)
_NON_BASE_LABEL = re.compile(r"\b(?:update|dlc|part)\b", re.IGNORECASE)
_BASE_FILENAME = re.compile(r"(?:^|[ _-])base(?:[ _.-]|$)", re.IGNORECASE)
_XBOX_TOKEN = re.compile(r"\bxbox\b", re.IGNORECASE)
_SEARCH_PAGE_PATH = re.compile(r"/(?:page/[1-9][0-9]*/)?")


class RomsLabSource(SwitchArchiveSource):
    name = "romslab"
    base_url = "https://romslab.com"
    consoles = ("switch", "switch2", "ps5", "xboxseriesx")
    allowed_hosts = (
        "romslab.com",
        "filekeeper.net",
        "dlproxy.uk",
        "datanodes.to",
        "fetchio.cc",
        "buzzheavier.com",
        "bzzhr.to",
        "gofile.io",
    )

    def __init__(self, console_entry: dict[str, object], base_url: str | None = None):
        super().__init__(console_entry, base_url)
        self._category = _CATEGORIES.get(self.platform, "")
        self._category_page_re = re.compile(
            re.escape(self._category) + r"(?:page/[1-9][0-9]*/)?$"
        )
        self._max_pages = 3 if self.platform == "xboxseriesx" else 10

    def _site_url(self, value: str, current: str) -> str:
        url = checked_url(urljoin(current, value.strip()), (self._base_host,))
        if (urlsplit(url).hostname or "").lower() != self._base_host:
            raise SourceUnavailable("RomsLab returned an offsite catalog link")
        return url

    def _filename_identifies_title(self, filename: str, target: str) -> bool:
        if filename_matches_title(filename, target):
            return True
        return self.platform == "xboxseriesx" and bool(_XBOX_TOKEN.search(filename))

    def _matches_entry(
        self, raw_title: str, classes: set[str], search: bool
    ) -> bool:
        if self.platform == "switch":
            if search and "category-switch-games-1" in classes:
                return True
            if _PLATFORM_TITLES["switch"].search(raw_title):
                return True
            if search:
                return False
            return not _OTHER_PLATFORMS.search(raw_title)
        if self.platform == "switch2":
            if _PLATFORM_TITLES["switch2"].search(raw_title):
                return True
            return search and "category-switch-2" in classes
        pattern = _PLATFORM_TITLES.get(self.platform)
        return bool(pattern and pattern.search(raw_title))

    def _entries(self, search: str | None = None) -> Iterator[tuple[str, str]]:
        if search is None and self.platform == "xboxseriesx":
            search = "Xbox"
        searching = search is not None
        url = urljoin(
            self.base_url,
            "/?" + urlencode({"s": search, "post_type": "post"})
            if searching
            else self._category,
        )
        pages: set[str] = set()
        posts: set[str] = set()
        stop = active_stop_event()
        while url not in pages and len(pages) < self._max_pages:
            if stop is not None and stop.is_set():
                raise DownloadCancelled("download cancelled")
            pages.add(url)
            cache_key = (self.name, "search", (self.platform, searching, url))
            cached = None
            if searching:
                with self._search_cache_lock:
                    cached = self._search_cache.get(cache_key)
            if cached is None:
                tree = HTMLParser(self._get(url))
                page_posts: list[str] = []
                page_matches: list[tuple[str, str]] = []
                for item in tree.css(_POSTS):
                    link = item.css_first("h2 a.post-title")
                    if link is None:
                        continue
                    href = link.attributes.get("href", "")
                    if not href:
                        continue
                    page = self._site_url(href, url)
                    page_posts.append(page)
                    raw_title = link.text(strip=True)
                    classes = set((item.attributes.get("class") or "").split())
                    if not self._matches_entry(raw_title, classes, searching):
                        continue
                    title = clean_title(raw_title)
                    if title and not _EXCLUDED_TITLE.search(raw_title):
                        page_matches.append((title, page))
                next_link = tree.css_first(".wp-pagenavi a.nextpostslink")
                raw_next_href: str | None = (
                    next_link.attributes.get("href", "")
                    if next_link is not None
                    else None
                )
                cached = (tuple(page_posts), tuple(page_matches), raw_next_href)
                if searching:
                    with self._search_cache_lock:
                        self._search_cache[cache_key] = cached

            page_posts_t, page_matches_t, raw_next_href = cached
            progress = False
            # Search pages may contain only other consoles; count all posts for progress.
            for page in page_posts_t:
                if page not in posts:
                    posts.add(page)
                    progress = True
            for title, page in page_matches_t:
                yield title, page
            if not progress or raw_next_href is None:
                return
            if not raw_next_href:
                raise SourceUnavailable("RomsLab pagination is missing its URL")
            next_url = self._site_url(raw_next_href, url)
            parsed = urlsplit(next_url)
            if not searching:
                valid = (
                    bool(self._category_page_re.match(parsed.path))
                    and not parsed.query
                )
            else:
                valid = bool(
                    _SEARCH_PAGE_PATH.fullmatch(parsed.path)
                ) and parse_qs(parsed.query) == {"s": [search], "post_type": ["post"]}
            if not valid:
                raise SourceUnavailable("RomsLab returned malformed pagination")
            url = next_url

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]:
        if not self.enabled:
            return []
        titles: dict[str, str] = {}
        for title, _ in self._entries():
            titles.setdefault(title_key(title), title)
            if limit > 0 and len(titles) >= limit:
                break
        return list(titles.values())

    def find_url_for_game(
        self, title: str, region_priority: list[str] | None = None
    ) -> DownloadCandidate | None:
        target = title_key(title)
        if not self.enabled or not target:
            return None
        for found, page in self._entries(clean_title(title)):
            if title_key(found) == target:
                return self._resolve_game(page, target, title)
        return None

    def _resolve_game(
        self,
        page: str,
        target: str,
        title: str | None = None,
    ) -> DownloadCandidate:
        tree = HTMLParser(self._get(page))
        heading = tree.css_first("h1.name")
        if (
            heading is None
            or _DEMO_TITLE.search(heading.text())
            or title_key(heading.text(strip=True)) != target
        ):
            raise SourceUnavailable(
                "RomsLab detail title does not match the requested game"
            )
        reasons: list[str] = []
        expected_title = title or target
        for link in tree.css(".btns a.btn-download"):
            label = link.text(strip=True)
            if _NON_BASE_LABEL.search(label):
                continue
            raw = link.attributes.get("href", "")
            if not raw:
                continue
            try:
                host_page = checked_url(urljoin(page, raw.strip()), self.allowed_hosts)
                host_parts = urlsplit(host_page)
                host = (host_parts.hostname or "").lower()
                if host == "datanodes.to":
                    raise SourceUnavailable(
                        "Datanodes base link requires a CAPTCHA; automatic resolution is unsupported"
                    )
                if host_matches(host, ("gofile.io",)):
                    raise SourceUnavailable(
                        "GoFile base link requires its account API and is currently unsupported"
                    )
                if host_matches(host, BUZZHEAVIER_HOSTS):
                    return self._buzzheavier(host_page, page, expected_title)
                if not host_matches(host, FILEKEEPER_HOSTS):
                    raise SourceUnavailable("unsupported base-game host")
                parts = host_parts.path.strip("/").split("/")
                if len(parts) not in (1, 2):
                    raise SourceUnavailable("Filekeeper returned an invalid file identity")
                filename = unquote(parts[1]) if len(parts) == 2 else ""
                if not filename:
                    return self._filekeeper(
                        host_page, "", page, expected_title=expected_title
                    )
                validate_candidate_filename(filename)
                if not self._filename_identifies_title(filename, expected_title):
                    raise SourceUnavailable(
                        "host filename does not match the requested base game"
                    )
                if (
                    label.casefold() != "download here"
                    and not _BASE_FILENAME.search(filename)
                    and not (
                        self.platform == "xboxseriesx" and _XBOX_TOKEN.search(filename)
                    )
                ):
                    raise SourceUnavailable(
                        "mirror filename does not identify a base game"
                    )
                return self._filekeeper(host_page, filename, page)
            except DownloadCancelled:
                raise
            except SourceUnavailable as exc:
                reasons.append(str(exc))
        reason = (
            "; ".join(dict.fromkeys(reasons))
            or "no resolvable base-game link (updates/DLC are not base games)"
        )
        raise SourceUnavailable("RomsLab base game unavailable: " + reason)

    def _buzzheavier(
        self, host_page: str, game_page: str, target: str
    ) -> DownloadCandidate:
        def check(filename: str) -> None:
            validate_candidate_filename(filename)
            if not self._filename_identifies_title(filename, target):
                raise SourceUnavailable(
                    "host filename does not match the requested base game"
                )

        return self._resolve_buzzheavier(host_page, game_page, check)

    def _filekeeper(
        self,
        host_page: str,
        filename: str,
        game_page: str,
        expected_title: str | None = None,
    ) -> DownloadCandidate:
        return resolve_filekeeper(
            self._request,
            host_page=host_page,
            filename=filename,
            game_page=game_page,
            source_name=self.name,
            expected_title=expected_title,
            filename_matcher=self._filename_identifies_title,
            sleep_fn=time.sleep,
        )
