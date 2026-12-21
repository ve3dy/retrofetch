"""Shared host link resolution, URL validation, and payload verification."""

from __future__ import annotations

import re
import time
import unicodedata
from collections.abc import Callable
from email.message import Message
from pathlib import Path
from typing import Any, Literal
from urllib.parse import unquote, urljoin, urlsplit

from selectolax.lexbor import LexborHTMLParser as HTMLParser

from retrofetch.http import active_stop_event
from retrofetch.sanitize import sanitize_filename
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable

_FORMAT_SUFFIX = re.compile(
    r"\s+(?:Nintendo\s+)?(?:Switch(?:\s*2)?|(?:PlayStation\s*)?PS[45]|Xbox(?:\s+Series\s+[XS])?)"
    r"(?=\s+(?:NSP|XCI|NSZ|XCZ|NUP|PKG|Free\b|ROM\b|Update\b|Base\b|eShop\b)|\s*[\[(]|\s*$).*$",
    re.IGNORECASE,
)
_NON_BASE = re.compile(
    r"(?:^|[\s._\-\[(])(?:updates?|dlcs?|upd)(?=[\s._\-\])\d]|$)",
    re.IGNORECASE,
)
_MULTIPART = re.compile(r"[._ -]part[._ -]*\d+\.(?:rar|zip|7z)$", re.IGNORECASE)
_FILENAME_EXT = re.compile(
    r"\.(?:rar|zip|7z|nsp|xci|nsz|xcz|nup|pkg|iso)$", re.IGNORECASE
)
_BRACKET_GROUP = re.compile(r"\[[^\]]*\]|\([^)]*\)")
_BASE_REMAINDER_MARKER = re.compile(
    r"(?:switch|nup|nsp|xci|nsz|xcz|pkg|ps[45]|xbox|ppsa|cusa|base|game|romsim|v\d)"
)
_ASCII_WORD_SPLIT = re.compile(r"[^a-z0-9]+")
_SHORT_ID_PATH = re.compile(r"/[A-Za-z0-9]+/?")
_ALNUM_ID = re.compile(r"[A-Za-z0-9]+")
_BUFFDRIVE_ONCLICK = re.compile(
    r"\s*window\.location\s*=\s*(['\"])([^'\"]+)\1\s*;\s*return\s+false\s*;?\s*"
)
_BUFFDRIVE_SUFFIX = re.compile(r"\s+-\s+BUFFDRIVE\s*$", re.IGNORECASE)
_FILEKEEPER_DIRECT_PATH = re.compile(
    r"/(?:download|f|d)/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?/?"
)
_SEPARATOR_RUN = re.compile(r"[ _-]+")

BUZZHEAVIER_HOSTS = ("buzzheavier.com", "bzzhr.to")
MEDIAFIRE_HOSTS = ("mediafire.com",)
FILEKEEPER_HOSTS = ("filekeeper.net",)
FILEKEEPER_DIRECT_HOSTS = ("dlproxy.uk", "fetchio.cc", "filekeeper.net")
BUFFDRIVE_HOSTS = ("buffdrive.com",)
BUFFDRIVE_DIRECT_HOSTS = ("buffdrive.xyz",)
PAYLOAD_SUFFIXES = frozenset(
    {
        ".nsp",
        ".xci",
        ".nsz",
        ".xcz",
        ".nup",
        ".pkg",
        ".zip",
        ".7z",
        ".rar",
    }
)

RequestFn = Callable[..., Any]
GetHtmlFn = Callable[[str], str]


def host_matches(host: str, hosts: tuple[str, ...]) -> bool:
    lowered = host.lower()
    return any(
        lowered == allowed or lowered.endswith("." + allowed)
        for allowed in hosts
        if allowed
    )


def parse_positive_int(value: str) -> int | None:
    stripped = value.strip()
    if not stripped.isascii() or not stripped.isdigit():
        return None
    parsed = int(stripped)
    return parsed if parsed > 0 else None


def content_disposition_filename(header_value: str) -> str | None:
    disposition = Message()
    disposition["Content-Disposition"] = header_value
    return disposition.get_filename()


def checked_url(url: str, hosts: tuple[str, ...]) -> str:
    """Keep untrusted page links and redirects on explicitly supported HTTPS hosts."""
    stripped = url.strip()
    try:
        parts = urlsplit(stripped)
        host = (parts.hostname or "").lower()
        valid = (
            parts.scheme == "https"
            and parts.port in (None, 443, 8443)
            and parts.username is None
            and parts.password is None
            and not parts.fragment
            and not any(ord(char) < 32 for char in url)
            and host_matches(host, hosts)
        )
    except ValueError:
        valid = False
    if not valid:
        raise SourceUnavailable(
            "archive returned an unsupported or unsafe URL", retryable=False
        )
    return stripped


def clean_title(text: str) -> str:
    text = " ".join(text.split())
    return _FORMAT_SUFFIX.sub("", text).strip()


def title_key(text: str) -> str:
    normalized = unicodedata.normalize("NFKD", clean_title(text)).casefold()
    return "".join(char for char in normalized if char.isalnum())


def filename_matches_title(filename: str, title: str) -> bool:
    """Return whether a host filename identifies the requested base-game title."""
    cleaned_title = clean_title(title)
    target = "".join(
        char
        for char in unicodedata.normalize("NFKD", cleaned_title).casefold()
        if char.isalnum()
    )
    if not target:
        return False
    name = unquote(filename.strip()).replace("\\", "/").rsplit("/", 1)[-1]
    name = _BRACKET_GROUP.sub(" ", _FILENAME_EXT.sub("", name))
    normalized = "".join(
        char
        for char in unicodedata.normalize("NFKD", name).casefold()
        if char.isalnum()
    )
    if not normalized:
        return False

    def prefix_match(key: str) -> bool:
        if normalized == key:
            return True
        if not normalized.startswith(key):
            return False
        remainder = normalized[len(key) :]
        if not remainder or remainder[0].isdigit():
            return False
        return bool(_BASE_REMAINDER_MARKER.search(remainder))

    if prefix_match(target):
        return True
    # Allow publisher prefixes dropped in filenames (e.g. "EA Sports UFC 5" -> "UFC 5 PS5").
    ascii_title = (
        unicodedata.normalize("NFKD", cleaned_title)
        .encode("ascii", "ignore")
        .decode()
        .casefold()
    )
    target_words = [word for word in _ASCII_WORD_SPLIT.split(ascii_title) if word]
    for drop in range(1, min(2, len(target_words) - 1) + 1):
        suffix = "".join(target_words[drop:])
        if len(target_words) - drop >= 2 and len(suffix) >= 4 and prefix_match(suffix):
            return True
    return False


def validate_candidate_filename(filename: str) -> str:
    unquoted = unquote(filename.strip())
    if (
        not unquoted
        or "/" in unquoted
        or "\\" in unquoted
        or any(ord(char) < 32 for char in unquoted)
        or Path(unquoted).suffix.lower() not in PAYLOAD_SUFFIXES
        or _NON_BASE.search(unquoted)
        or _MULTIPART.search(unquoted)
    ):
        raise SourceUnavailable(
            "archive link is not a standalone base-game file", retryable=False
        )
    return unquoted


def candidate_for(
    url: str,
    filename: str,
    source: str,
    *,
    game_page: str,
    host_page: str,
    expected_size: int | None = None,
) -> DownloadCandidate:
    unquoted = validate_candidate_filename(filename)
    return DownloadCandidate(
        url=url,
        filename=sanitize_filename(unquoted),
        source=source,
        expected_size=expected_size,
        extra={"game_page": game_page, "host_page": host_page},
    )


def resolve_buzzheavier(
    request_fn: RequestFn,
    get_html_fn: GetHtmlFn,
    *,
    host_page: str,
    game_page: str,
    source_name: str,
    validate_filename: Callable[[str], None],
    invalid_path_message: str = "Buzzheavier requires a single-file page",
) -> DownloadCandidate:
    host_parts = urlsplit(host_page)
    if not _SHORT_ID_PATH.fullmatch(host_parts.path):
        raise SourceUnavailable(invalid_path_message)
    tree = HTMLParser(get_html_fn(host_page))
    title = tree.css_first("title")
    buttons = tree.css("a.download-btn[hx-get]")
    if title is None or len(buttons) != 1:
        raise SourceUnavailable("Buzzheavier did not provide a single-file download")
    filename = unquote(title.text(strip=True))
    validate_filename(filename)
    endpoint = checked_url(
        urljoin(host_page, buttons[0].attributes.get("hx-get") or ""),
        BUZZHEAVIER_HOSTS,
    )
    endpoint_parts = urlsplit(endpoint)
    if (
        endpoint_parts.hostname != host_parts.hostname
        or endpoint_parts.path != host_parts.path.rstrip("/") + "/download"
    ):
        raise SourceUnavailable("Buzzheavier returned an invalid download endpoint")
    response = request_fn(
        "GET",
        endpoint,
        headers={
            "HX-Request": "true",
            "HX-Current-URL": host_page,
            "Referer": host_page,
        },
        follow_redirects=False,
    )
    direct = response.headers.get("HX-Redirect")
    if response.status_code != 204 or not direct:
        raise SourceUnavailable(
            "Buzzheavier challenge or download redirect unavailable"
        )
    return candidate_for(
        checked_url(direct, BUZZHEAVIER_HOSTS),
        filename,
        source_name,
        game_page=game_page,
        host_page=host_page,
    )


def resolve_mediafire(
    request_fn: RequestFn,
    get_html_fn: GetHtmlFn,
    *,
    page_url: str,
    source_name: str,
) -> DownloadCandidate:
    parts = urlsplit(page_url).path.strip("/").split("/")
    if (
        len(parts) < 2
        or parts[0].casefold() != "file"
        or not _ALNUM_ID.fullmatch(parts[1])
    ):
        raise SourceUnavailable("MediaFire returned an invalid file link")
    tree = HTMLParser(get_html_fn(page_url))
    directs: set[str] = set()
    for anchor in tree.css("a[href]"):
        href = (anchor.attributes.get("href") or "").strip()
        try:
            direct = checked_url(href, MEDIAFIRE_HOSTS)
        except SourceUnavailable:
            continue
        host = (urlsplit(direct).hostname or "").lower()
        if host.startswith("download") and host.endswith(".mediafire.com"):
            directs.add(direct)
    if len(directs) != 1:
        raise SourceUnavailable("MediaFire did not provide one direct download link")
    direct = directs.pop()
    metadata = request_fn("HEAD", direct)
    if metadata.status_code != 200:
        raise SourceUnavailable("MediaFire direct download is unavailable")
    filename = content_disposition_filename(
        metadata.headers.get("Content-Disposition", "")
    ) or unquote(urlsplit(direct).path.rsplit("/", 1)[-1])
    if not filename:
        raise SourceUnavailable("MediaFire direct download has no filename")
    return candidate_for(
        direct,
        filename,
        source_name,
        game_page=page_url,
        host_page=page_url,
        expected_size=parse_positive_int(metadata.headers.get("Content-Length", "")),
    )


def resolve_buffdrive(
    request_fn: RequestFn,
    get_html_fn: GetHtmlFn,
    *,
    host_page: str,
    game_page: str,
    source_name: str,
    validate_filename: Callable[[str], None],
) -> DownloadCandidate:
    host_parts = urlsplit(host_page)
    if not _SHORT_ID_PATH.fullmatch(host_parts.path):
        raise SourceUnavailable("Buffdrive requires a single-file page")
    tree = HTMLParser(get_html_fn(host_page))
    title = tree.css_first("title")
    endpoints: set[str] = set()
    for node in tree.css("[onclick]"):
        match = _BUFFDRIVE_ONCLICK.fullmatch(node.attributes["onclick"] or "")
        if match:
            endpoints.add(checked_url(match[2], BUFFDRIVE_HOSTS))
    if title is None or len(endpoints) != 1:
        raise SourceUnavailable(
            "Buffdrive did not provide one supported download button"
        )
    filename = _BUFFDRIVE_SUFFIX.sub("", title.text(strip=True))
    validate_filename(filename)
    endpoint = endpoints.pop()
    endpoint_parts = urlsplit(endpoint)
    if (
        endpoint_parts.hostname != "buffdrive.com"
        or endpoint_parts.path != host_parts.path
        or not endpoint_parts.query.startswith("pt=")
    ):
        raise SourceUnavailable("Buffdrive returned an invalid download endpoint")
    response = request_fn(
        "GET",
        endpoint,
        headers={"Referer": host_page},
        follow_redirects=False,
    )
    direct = response.headers.get("Location")
    if response.status_code != 302 or not direct:
        raise SourceUnavailable("Buffdrive download redirect unavailable")
    return candidate_for(
        checked_url(direct, BUFFDRIVE_DIRECT_HOSTS),
        filename,
        source_name,
        game_page=game_page,
        host_page=host_page,
    )


def resolve_filekeeper(
    request_fn: RequestFn,
    *,
    host_page: str,
    filename: str,
    game_page: str,
    source_name: str,
    expected_title: str | None = None,
    filename_matcher: Callable[[str, str], bool] = filename_matches_title,
    sleep_fn: Callable[[float], None] | None = None,
) -> DownloadCandidate:
    parts = urlsplit(host_page).path.strip("/").split("/")
    if len(parts) not in (1, 2) or not _ALNUM_ID.fullmatch(parts[0]):
        raise SourceUnavailable("Filekeeper returned an invalid file identity")
    response = request_fn("GET", host_page)
    download_page = checked_url(str(response.url), FILEKEEPER_HOSTS)
    download_parts = urlsplit(download_page)
    if download_parts.hostname != "filekeeper.net" or download_parts.path != "/download":
        raise SourceUnavailable("Filekeeper did not present its download form")
    tree = HTMLParser(response.text)
    form = tree.css_first("#download-countdown")
    if form is None:
        raise SourceUnavailable("Filekeeper download form is unavailable")
    attrs = form.attributes
    if (
        attrs.get("data-has-password") != "false"
        or attrs.get("data-has-captcha") != "false"
        or tree.css_first(".cf-turnstile, .g-recaptcha, input[type=password]")
    ):
        raise SourceUnavailable(
            "Filekeeper requires a password or CAPTCHA; automatic resolution is unsupported"
        )
    if attrs.get("data-code") != parts[0]:
        raise SourceUnavailable("Filekeeper file identity changed")
    countdown = attrs.get("data-countdown") or ""
    if not countdown.isascii() or not countdown.isdigit():
        raise SourceUnavailable("Filekeeper has an unsupported countdown")
    seconds = int(countdown)
    if not 0 <= seconds <= 60:
        raise SourceUnavailable("Filekeeper has an unsupported countdown")
    stop = active_stop_event()
    if stop is not None:
        if stop.wait(seconds):
            raise DownloadCancelled("download cancelled")
    else:
        (sleep_fn or time.sleep)(seconds)
    method_post: Literal["POST"] = "POST"
    result = request_fn(
        method_post,
        download_page,
        headers={"Referer": download_page},
        data={
            "op": "download2",
            "id": parts[0],
            "rand": attrs.get("data-rand") or "",
            "referer": attrs.get("data-referer") or "",
            "method_free": attrs.get("data-method") or "Free download",
            "down_direct": "1",
        },
        follow_redirects=False,
    )
    location = result.headers.get("Location", "")
    if result.status_code != 302 or not location:
        raise SourceUnavailable("Filekeeper did not issue a direct download redirect")
    direct = checked_url(location, FILEKEEPER_DIRECT_HOSTS)
    direct_path = urlsplit(direct).path
    if not _FILEKEEPER_DIRECT_PATH.fullmatch(direct_path):
        raise SourceUnavailable("Filekeeper returned an unsupported download URL")
    metadata = request_fn("HEAD", direct)
    if metadata.status_code != 200:
        raise SourceUnavailable("Filekeeper direct download is unavailable")
    actual_filename = content_disposition_filename(
        metadata.headers.get("Content-Disposition", "")
    )
    if not actual_filename:
        basename = unquote(direct_path.rstrip("/").rsplit("/", 1)[-1])
        if Path(basename).suffix.lower() in PAYLOAD_SUFFIXES:
            actual_filename = basename
    if not actual_filename:
        raise SourceUnavailable("Filekeeper direct download has no filename identity")
    validate_candidate_filename(actual_filename)
    if filename:
        if (
            _SEPARATOR_RUN.sub(" ", unquote(actual_filename)).casefold()
            != _SEPARATOR_RUN.sub(" ", filename).casefold()
        ):
            raise SourceUnavailable(
                "Filekeeper direct download filename does not match the base game"
            )
    elif not expected_title or not filename_matcher(actual_filename, expected_title):
        raise SourceUnavailable(
            "Filekeeper direct download filename does not match the base game"
        )
    return candidate_for(
        direct,
        filename or actual_filename,
        source_name,
        game_page=game_page,
        host_page=host_page,
        expected_size=parse_positive_int(metadata.headers.get("Content-Length", "")),
    )
