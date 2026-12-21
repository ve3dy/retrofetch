from __future__ import annotations

import re
from collections.abc import Iterator
from urllib.parse import urlencode, urljoin, urlsplit

from selectolax.lexbor import LexborHTMLParser as HTMLParser

from retrofetch.http import active_stop_event
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._host_resolvers import (
    BUZZHEAVIER_HOSTS,
    checked_url,
    clean_title,
    host_matches,
    resolve_buffdrive,
    title_key,
)
from retrofetch.sources._switch_archive import SwitchArchiveSource

_SWITCH2_RE = re.compile(r"\bSwitch\s*2\b", re.IGNORECASE)
_DEMO_RE = re.compile(r"\bdemo\b", re.IGNORECASE)
_BASE_GAME_RE = re.compile(r"^BASE\s+GAME\b", re.IGNORECASE)
_BUNDLED_RE = re.compile(r"\b(?:update|dlc|part\s*\d+)\b", re.IGNORECASE)
_ROMSIM_FILENAME = re.compile(
    r"(.+)-BASE(?:-(?:NSP|XCI|NSZ|XCZ|NUP))?(?:-Romsim(?:\.com)?)?\.(?:rar|zip|7z|nsp|xci|nsz|xcz|nup)",
    re.IGNORECASE,
)
_MAX_PAGES = 50


class RomsimSource(SwitchArchiveSource):
    name = "romsim"
    base_url = "https://romsim.net/"
    consoles = ("switch", "switch2")
    allowed_hosts = (
        "romsim.net",
        "bzzhr.to",
        "buzzheavier.com",
        "buffdrive.com",
        "buffdrive.xyz",
    )

    def _site_url(self, href: str, root: str) -> str:
        try:
            url = checked_url(urljoin(root, href), (self._base_host,))
        except ValueError as exc:
            raise SourceUnavailable("ROMsIM returned a malformed catalog link") from exc
        if (urlsplit(url).hostname or "").lower() != self._base_host:
            raise SourceUnavailable("ROMsIM returned an offsite catalog link")
        return url

    def _posts(
        self, index: str, selector: str, *, use_cache: bool = False
    ) -> Iterator[tuple[str, str]]:
        page = index
        visited: set[str] = set()
        seen: set[str] = set()
        index_parts = urlsplit(index)
        root = index_parts.path.rstrip("/")
        index_query = index_parts.query
        next_page_re = re.compile(re.escape(root) + r"/page/[1-9]\d*/?$")
        stop = active_stop_event()
        while page not in visited and len(visited) < _MAX_PAGES:
            if stop is not None and stop.is_set():
                raise DownloadCancelled("download cancelled")
            visited.add(page)
            cache_key = (self.name, "search", (self.platform, selector, page))
            cached = None
            if use_cache:
                with self._search_cache_lock:
                    cached = self._search_cache.get(cache_key)
            if cached is None:
                tree = HTMLParser(self._get(page))
                page_entries: list[tuple[str, str, str]] = []
                for anchor in tree.css(selector):
                    href = (anchor.attributes.get("href") or "").strip()
                    if not href or href.startswith(("#", "?")):
                        raise SourceUnavailable("ROMsIM returned a malformed game link")
                    url = self._site_url(href, self.base_url)
                    raw_title = anchor.text(separator=" ", strip=True)
                    if _DEMO_RE.search(raw_title) or not self._matches_platform(
                        raw_title
                    ):
                        continue
                    title = clean_title(raw_title)
                    key = title_key(title)
                    if key:
                        page_entries.append((title, key, url))
                next_link = tree.css_first(".pages-nav .the-next-page a[href]")
                raw_next_href: str | None = (
                    (next_link.attributes["href"] or "")
                    if next_link is not None
                    else None
                )
                cached = (tuple(page_entries), raw_next_href)
                if use_cache:
                    with self._search_cache_lock:
                        self._search_cache[cache_key] = cached

            page_entries_t, raw_next_href = cached
            progress = False
            for title, key, url in page_entries_t:
                if key not in seen:
                    seen.add(key)
                    progress = True
                    yield title, url
            if not progress or raw_next_href is None:
                return
            # ROMsIM's page/N/ links are archive-root relative, not current-page relative.
            page = self._site_url(raw_next_href, index)
            parts = urlsplit(page)
            if not next_page_re.match(parts.path):
                raise SourceUnavailable("ROMsIM returned a malformed pagination link")
            if index_query and not parts.query:
                page += "?" + index_query

    def _matches_platform(self, raw_title: str) -> bool:
        is_switch2 = bool(_SWITCH2_RE.search(raw_title))
        return is_switch2 if self.platform == "switch2" else not is_switch2

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]:
        if not self.enabled:
            return []
        if self.platform == "switch2":
            index = (
                self.base_url.rstrip("/")
                + "/?"
                + urlencode({"s": "Switch 2"})
            )
            selector = "h2.thumb-title a[href]"
        else:
            index = self.base_url.rstrip("/") + "/top-games/"
            selector = "h2.post-title a[href]"
        titles: list[str] = []
        for title, _ in self._posts(index, selector):
            titles.append(title)
            if limit > 0 and len(titles) >= limit:
                break
        return titles

    def find_url_for_game(
        self, title: str, region_priority: list[str] | None = None
    ) -> DownloadCandidate | None:
        target = title_key(title)
        if not self.enabled or not target:
            return None
        index = self.base_url.rstrip("/") + "/?" + urlencode({"s": title})
        for found, page in self._posts(
            index, "h2.thumb-title a[href]", use_cache=True
        ):
            if title_key(found) == target:
                return self._resolve_game(page, title)
        return None

    def _resolve_game(self, page: str, expected_title: str) -> DownloadCandidate:
        tree = HTMLParser(self._get(page))
        heading = tree.css_first("h1")
        actual_title = heading.text(separator=" ", strip=True) if heading else ""
        if (
            not actual_title
            or _DEMO_RE.search(actual_title)
            or title_key(actual_title) != title_key(expected_title)
        ):
            raise SourceUnavailable(
                "ROMsIM detail title does not match the selected game"
            )
        content = tree.css_first(".entry-content")
        bases: list[list[str]] = []
        in_downloads = False
        if content is not None:
            for node in content.css("h4, p"):
                if node.tag == "h4":
                    in_downloads = node.text(strip=True).casefold() == "download links"
                    continue
                label = node.css_first("strong")
                if not in_downloads or label is None:
                    continue
                text = label.text(separator=" ", strip=True)
                if not _BASE_GAME_RE.match(text):
                    continue
                if _BUNDLED_RE.search(node.text(separator=" ")):
                    raise SourceUnavailable("ROMsIM base game is bundled or multipart")
                bases.append(
                    [
                        (a.attributes["href"] or "")
                        for a in node.css("a.shortc-button[href]")
                    ]
                )
        if len(bases) != 1 or not bases[0]:
            raise SourceUnavailable("ROMsIM has no unambiguous base-game mirrors")
        failures: list[str] = []
        mirrors = list(dict.fromkeys(bases[0]))
        try:
            hosts = [urlsplit(urljoin(page, href)).hostname for href in mirrors]
        except ValueError as exc:
            raise SourceUnavailable("ROMsIM returned a malformed mirror link") from exc
        if len(set(hosts)) != len(hosts):
            raise SourceUnavailable("ROMsIM has ambiguous same-host base-game files")
        for href in mirrors:
            host_page = urljoin(page, href)
            host = (urlsplit(host_page).hostname or "").lower()
            if host_matches(host, ("gofile.io",)):
                failures.append("GoFile requires an unsupported resolver")
                continue
            try:
                host_page = checked_url(host_page, self.allowed_hosts)
                if host_matches(host, BUZZHEAVIER_HOSTS):
                    return self._buzzheavier(host_page, page, expected_title)
                if host == "buffdrive.com":
                    return self._buffdrive(host_page, page, expected_title)
                failures.append("unsupported base-game host")
            except DownloadCancelled:
                raise
            except SourceUnavailable as exc:
                failures.append(str(exc))
        raise SourceUnavailable(
            "ROMsIM base-game mirrors unavailable: " + "; ".join(failures)
        )

    def _buzzheavier(
        self, host_page: str, game_page: str, expected_title: str
    ) -> DownloadCandidate:
        return self._resolve_buzzheavier(
            host_page,
            game_page,
            lambda filename: self._check_filename(filename, expected_title),
            invalid_path_message="Buzzheavier legacy/folder links are unsupported",
        )

    def _buffdrive(
        self, host_page: str, game_page: str, expected_title: str
    ) -> DownloadCandidate:
        return resolve_buffdrive(
            self._request,
            self._get,
            host_page=host_page,
            game_page=game_page,
            source_name=self.name,
            validate_filename=lambda filename: self._check_filename(
                filename, expected_title
            ),
        )

    @staticmethod
    def _check_filename(filename: str, expected_title: str) -> None:
        match = _ROMSIM_FILENAME.fullmatch(filename)
        if match is None or title_key(match[1]) != title_key(expected_title):
            raise SourceUnavailable(
                "ROMsIM host file does not match the selected base game"
            )
