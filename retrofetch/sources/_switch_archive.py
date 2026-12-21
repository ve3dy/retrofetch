"""Shared metadata transport and safe HTTP transfers for Switch archives."""

from __future__ import annotations

import threading
import time  # noqa: F401 - preserved for test monkeypatch hook compatibility
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal
from urllib.parse import urljoin, urlsplit

if TYPE_CHECKING:
    from typing import Self

from curl_cffi.requests import Response, Session

from retrofetch.downloader import (
    finalize_staged_candidate,
    stream_http_download,
)
from retrofetch.events import EventBus
from retrofetch.http import HostRateLimiter, active_stop_event
from retrofetch.sanitize import sanitize_filename
from retrofetch.sources import DownloadCancelled, DownloadCandidate, SourceUnavailable
from retrofetch.sources._cloudflare_base import (
    CloudflareBlocked,
    health,
    is_cloudflare_challenge,
    is_dead,
)
from retrofetch.sources._host_resolvers import (
    BUZZHEAVIER_HOSTS,
    PAYLOAD_SUFFIXES,
    candidate_for,
    checked_url,
    clean_title,
    filename_matches_title,
    host_matches,
    parse_positive_int,
    resolve_buzzheavier,
    title_key,
    validate_candidate_filename,
)

__all__ = [
    "BUZZHEAVIER_HOSTS",
    "PAYLOAD_SUFFIXES",
    "SwitchArchiveSource",
    "candidate_for",
    "checked_url",
    "clean_title",
    "filename_matches_title",
    "host_matches",
    "parse_positive_int",
    "title_key",
    "validate_candidate_filename",
]

_MAX_METADATA_BYTES = 4 * 1024 * 1024
_SWITCH_HOST_MIN_INTERVAL_S = 0.25
_SWITCH_HOST_LIMITER = HostRateLimiter(min_interval_s=_SWITCH_HOST_MIN_INTERVAL_S)


def _wait_switch_host_slot(url: str, *, source_name: str = "switch_archive") -> None:
    _SWITCH_HOST_LIMITER.wait_for_slot(
        url,
        source_name=source_name,
        stop_event=active_stop_event(),
    )


class SwitchArchiveSource:
    name: str
    base_url: str
    allowed_hosts: tuple[str, ...]
    consoles: tuple[str, ...] = ("switch",)

    def __init__(
        self, console_entry: dict[str, Any], base_url: str | None = None
    ) -> None:
        self.shortname = str(console_entry.get("shortname") or "")
        self.enabled = self.shortname in self.consoles
        self.platform = self.shortname if self.enabled else ""
        self.base_url = (base_url or self.base_url).rstrip("/") + "/"
        self._base_host = (urlsplit(self.base_url).hostname or "").lower()
        if self._base_host and self._base_host not in self.allowed_hosts:
            self.allowed_hosts = (*self.allowed_hosts, self._base_host)
        self._session: Session | None = None
        self._session_lock = threading.Lock()
        self._search_cache: dict[Any, Any] = {}
        self._search_cache_lock = threading.Lock()

    def bind_shared_cache(self, shared: dict[Any, Any]) -> None:
        bucket = shared.setdefault(
            (self.name, "search_cache", self.base_url),
            {"cache": {}, "lock": threading.Lock()},
        )
        self._search_cache = bucket["cache"]
        self._search_cache_lock = bucket["lock"]

    def _get_session(self) -> Session:
        with self._session_lock:
            if self._session is None:
                # Browser-compatible TLS, not a CAPTCHA solver. Challenges fail closed.
                self._session = Session(impersonate="chrome")
            return self._session

    def close(self) -> None:
        with self._session_lock:
            session = self._session
            self._session = None
        if session is not None:
            try:
                session.close()
            except OSError:
                pass

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def _request(
        self,
        method: Literal["GET", "POST", "HEAD"],
        url: str,
        *,
        headers: dict[str, str] | None = None,
        data: dict[str, str] | None = None,
        follow_redirects: bool = True,
    ) -> Response:
        if is_dead(self.name):
            raise SourceUnavailable(f"{self.name} marked dead for session")
        session = self._get_session()
        try:
            for _ in range(6):
                url = checked_url(url, self.allowed_hosts)
                _wait_switch_host_slot(url, source_name=self.name)
                response = session.request(
                    method,
                    url,
                    headers=headers,
                    data=data,
                    timeout=30,
                    allow_redirects=False,
                    stream=True,
                )
                try:
                    _SWITCH_HOST_LIMITER.record_status(url, response.status_code)
                    redirect = response.status_code in (301, 302, 303, 307, 308)
                    expect_html = (
                        not redirect
                        and method != "HEAD"
                        and response.status_code != 204
                    )
                    if expect_html:
                        content_type = response.headers.get("Content-Type", "").lower()
                        if "text/html" not in content_type:
                            raise SourceUnavailable(
                                f"{self.name} expected an HTML metadata page",
                                retryable=False,
                            )
                        declared = parse_positive_int(
                            response.headers.get("Content-Length", "")
                        )
                        if declared is not None and declared > _MAX_METADATA_BYTES:
                            raise SourceUnavailable(
                                f"{self.name} metadata page is too large",
                                retryable=False,
                            )
                        chunks: list[bytes] = []
                        size = 0
                        stop = active_stop_event()
                        for chunk in response.iter_content():
                            if stop is not None and stop.is_set():
                                raise DownloadCancelled("download cancelled")
                            size += len(chunk)
                            if size > _MAX_METADATA_BYTES:
                                raise SourceUnavailable(
                                    f"{self.name} metadata page is too large",
                                    retryable=False,
                                )
                            chunks.append(chunk)
                        response.content = b"".join(chunks)
                finally:
                    response.close()
                if expect_html and is_cloudflare_challenge(response.text):
                    raise CloudflareBlocked(
                        f"{self.name} requires an interactive Cloudflare challenge",
                        retryable=False,
                    )
                if response.status_code >= 400:
                    raise SourceUnavailable(
                        f"{self.name} HTTP {response.status_code}",
                        retryable=response.status_code in (408, 429)
                        or response.status_code >= 500,
                    )
                if redirect and follow_redirects:
                    location = response.headers.get("Location")
                    if not location:
                        raise SourceUnavailable(
                            f"{self.name} redirect has no destination", retryable=False
                        )
                    next_url = checked_url(urljoin(url, location), self.allowed_hosts)
                    if urlsplit(next_url).hostname != urlsplit(url).hostname:
                        headers = None
                    if response.status_code == 303 or (
                        method == "POST" and response.status_code in (301, 302)
                    ):
                        method, data = "GET", None
                    url = next_url
                    continue
                health(self.name).record_success()
                return response
            raise SourceUnavailable(
                f"{self.name} too many metadata redirects", retryable=False
            )
        except DownloadCancelled:
            raise
        except CloudflareBlocked:
            health(self.name).record_failure()
            raise
        except SourceUnavailable as exc:
            if exc.retryable:
                health(self.name).record_failure()
            raise
        except Exception as exc:
            health(self.name).record_failure()
            # HTTP exception messages can contain signed URLs and host tokens.
            raise SourceUnavailable(
                f"{self.name} metadata request failed ({type(exc).__name__})"
            ) from exc

    def _get(self, url: str) -> str:
        return self._request("GET", url).text

    def _resolve_buzzheavier(
        self,
        host_page: str,
        game_page: str,
        validate_filename: Callable[[str], None],
        *,
        invalid_path_message: str = "Buzzheavier requires a single-file page",
    ) -> DownloadCandidate:
        return resolve_buzzheavier(
            self._request,
            self._get,
            host_page=host_page,
            game_page=game_page,
            source_name=self.name,
            validate_filename=validate_filename,
            invalid_path_message=invalid_path_message,
        )

    def download(
        self,
        candidate: DownloadCandidate,
        dest_dir: Path,
        *,
        event_bus: EventBus | None = None,
    ) -> Path:
        checked_url(candidate.url, self.allowed_hosts)
        if (
            candidate.source != self.name
            or Path(candidate.filename).name != candidate.filename
            or "\\" in candidate.filename
        ):
            raise SourceUnavailable(
                "archive candidate identity is invalid", retryable=False
            )
        dest_dir = Path(dest_dir)
        dest_dir.mkdir(parents=True, exist_ok=True)
        filename = sanitize_filename(candidate.filename, str(dest_dir))
        destination = dest_dir / filename
        if not destination.resolve(strict=False).is_relative_to(
            dest_dir.resolve(strict=False)
        ):
            raise SourceUnavailable(
                "archive destination escapes target directory", retryable=False
            )
        if destination.exists() or destination.is_symlink():
            raise SourceUnavailable(
                "refusing to overwrite an existing archive file", retryable=False
            )
        staging = dest_dir / f".retrofetch-{self.name}"
        if staging.is_symlink() or (staging.exists() and not staging.is_dir()):
            raise SourceUnavailable(
                "archive staging directory is not a regular directory", retryable=False
            )
        staging.mkdir(exist_ok=True)
        staged = staging / sanitize_filename(candidate.filename, str(staging))
        part = staged.with_suffix(staged.suffix + ".part")
        for path in (staged, part):
            if path.is_symlink() or (path.exists() and not path.is_file()):
                raise SourceUnavailable(
                    "archive staging file is not a regular file", retryable=False
                )
        stream_http_download(
            candidate.url,
            staged,
            event_bus=event_bus,
            event_game=candidate.filename,
            source_name=self.name,
            expected_size=candidate.expected_size,
        )
        return finalize_staged_candidate(
            staged,
            staging_root=staging,
            target_dir=dest_dir,
            candidate=candidate,
        ).path
