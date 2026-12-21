from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, Protocol, runtime_checkable

from retrofetch.events import EventBus


class SourceUnavailable(Exception):
    """Raised when a source cannot fulfill a request (down, rate-limited, CF-blocked)."""

    def __init__(
        self,
        message: str,
        *,
        retryable: bool = True,
        retry_after: float | None = None,
    ) -> None:
        super().__init__(message)
        self.retryable = retryable
        self.retry_after = retry_after


class DownloadCancelled(SourceUnavailable):
    """Raised when the shared stop token halts an active transfer."""

    def __init__(self, message: str = "download cancelled") -> None:
        super().__init__(message, retryable=False)


@dataclass
class DownloadCandidate:
    url: str
    filename: str
    source: str
    expected_size: int | None = None
    expected_sha1: str | None = None
    expected_crc32: str | None = None
    extra: dict[str, object] | None = None
    transport: Literal["http", "torrent"] = "http"


ProgressCallback = Callable[[int, int], None]


@runtime_checkable
class DownloadSource(Protocol):
    name: str

    def download(
        self,
        candidate: DownloadCandidate,
        dest_dir: Path,
        *,
        event_bus: EventBus | None = None,
    ) -> Path: ...


@runtime_checkable
class SourceAdapter(DownloadSource, Protocol):
    def find_url_for_game(
        self, title: str, region_priority: list[str] | None = None
    ) -> DownloadCandidate | None: ...

    def list_popular(
        self, limit: int, region_priority: list[str] | None = None
    ) -> list[str]: ...
