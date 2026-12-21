"""Shared HTTP client pooling, transfer context, rate limiting, and pause/cancel helpers."""

from __future__ import annotations

import contextvars
import importlib.util
import threading
import time
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urlsplit

import httpx

from retrofetch import __version__
from retrofetch.sources import DownloadCancelled, SourceUnavailable

if TYPE_CHECKING:
    from retrofetch.dat import FileHashes

USER_AGENT = f"retrofetch/{__version__} (+https://gitlab.com/ve3dy/retrofetch)"
_ORIGINAL_HTTPX_CLIENT = httpx.Client
_HTTP2_AVAILABLE = importlib.util.find_spec("h2") is not None
_UNSET: Any = object()


@dataclass
class TransferContext:
    http_client: httpx.Client | None = None
    stop_event: threading.Event | None = None
    pause_event: threading.Event | None = None
    wanted_hashes: tuple[bool, bool, bool] | None = None
    hashes: dict[Path, tuple[int, FileHashes]] = field(default_factory=dict)


_TRANSFER_CONTEXT: contextvars.ContextVar[TransferContext | None] = (
    contextvars.ContextVar("_TRANSFER_CONTEXT", default=None)
)


@contextmanager
def transfer_context(
    *,
    http_client: Any = _UNSET,
    stop_event: Any = _UNSET,
    pause_event: Any = _UNSET,
    wanted_hashes: Any = _UNSET,
    new_hash_scope: bool = False,
) -> Generator[TransferContext, None, None]:
    """Bind transfer-scoped state using a single ContextVar."""
    parent = _TRANSFER_CONTEXT.get()
    use_new_hashes = new_hash_scope or wanted_hashes is not _UNSET
    ctx = TransferContext(
        http_client=(
            parent.http_client
            if (http_client is _UNSET and parent is not None)
            else (None if http_client is _UNSET else http_client)
        ),
        stop_event=(
            parent.stop_event
            if (stop_event is _UNSET and parent is not None)
            else (None if stop_event is _UNSET else stop_event)
        ),
        pause_event=(
            parent.pause_event
            if (pause_event is _UNSET and parent is not None)
            else (None if pause_event is _UNSET else pause_event)
        ),
        wanted_hashes=(
            parent.wanted_hashes
            if (wanted_hashes is _UNSET and parent is not None)
            else (None if wanted_hashes is _UNSET else wanted_hashes)
        ),
        hashes={} if (use_new_hashes or parent is None) else parent.hashes,
    )
    token = _TRANSFER_CONTEXT.set(ctx)
    try:
        yield ctx
    finally:
        _TRANSFER_CONTEXT.reset(token)


def active_transfer_context() -> TransferContext | None:
    return _TRANSFER_CONTEXT.get()


def active_http_client() -> httpx.Client | None:
    ctx = _TRANSFER_CONTEXT.get()
    client = ctx.http_client if ctx is not None else None
    return client if isinstance(client, httpx.Client) else None


def active_stop_event() -> threading.Event | None:
    ctx = _TRANSFER_CONTEXT.get()
    event = ctx.stop_event if ctx is not None else None
    return event if isinstance(event, threading.Event) else None


def active_pause_event() -> threading.Event | None:
    ctx = _TRANSFER_CONTEXT.get()
    event = ctx.pause_event if ctx is not None else None
    return event if isinstance(event, threading.Event) else None


def active_wanted_hashes() -> tuple[bool, bool, bool] | None:
    ctx = _TRANSFER_CONTEXT.get()
    return ctx.wanted_hashes if ctx is not None else None


def stash_transfer_hashes(path: Path, size: int, hashes: FileHashes) -> None:
    if hashes.is_empty:
        return
    ctx = _TRANSFER_CONTEXT.get()
    if ctx is None:
        return
    ctx.hashes[Path(path).resolve(strict=False)] = (size, hashes)


def move_transfer_hashes(src: Path, dst: Path) -> None:
    ctx = _TRANSFER_CONTEXT.get()
    if ctx is None:
        return
    entry = ctx.hashes.pop(Path(src).resolve(strict=False), None)
    if entry is not None:
        ctx.hashes[Path(dst).resolve(strict=False)] = entry


def pop_transfer_hashes(path: Path) -> tuple[int, FileHashes] | None:
    ctx = _TRANSFER_CONTEXT.get()
    if ctx is None:
        return None
    return ctx.hashes.pop(Path(path).resolve(strict=False), None)


def create_http_client(
    timeout: float = 60.0,
    *,
    max_connections: int = 20,
    max_keepalive_connections: int = 10,
) -> httpx.Client:
    limits = httpx.Limits(
        max_connections=max_connections,
        max_keepalive_connections=max_keepalive_connections,
    )
    return httpx.Client(
        timeout=timeout,
        follow_redirects=True,
        limits=limits,
        headers={"User-Agent": USER_AGENT},
        http2=_HTTP2_AVAILABLE,
    )


@contextmanager
def borrow_http_client(
    timeout: float = 60.0,
    *,
    fallback_client: httpx.Client | None = None,
) -> Generator[httpx.Client, None, None]:
    """Yield an active/fallback HTTP client or a fresh temporary client."""
    if httpx.Client is not _ORIGINAL_HTTPX_CLIENT:
        with create_http_client(timeout=timeout) as client:
            yield client
        return
    active = active_http_client()
    if active is not None:
        yield active
        return
    if fallback_client is not None:
        yield fallback_client
        return
    with create_http_client(timeout=timeout) as client:
        yield client


def wait_if_paused(
    pause_event: threading.Event | None = None,
    stop_event: threading.Event | None = None,
    *,
    reason: str = "download cancelled",
) -> None:
    effective_pause = (
        pause_event if pause_event is not None else active_pause_event()
    )
    effective_stop = (
        stop_event if stop_event is not None else active_stop_event()
    )
    while effective_pause is not None and effective_pause.is_set():
        if effective_stop is not None and effective_stop.is_set():
            raise DownloadCancelled(reason)
        if effective_stop is not None:
            if effective_stop.wait(0.1):
                raise DownloadCancelled(reason)
        else:
            time.sleep(0.1)


def sleep_or_cancel(
    seconds: float,
    stop_event: threading.Event | None = None,
    *,
    reason: str = "download cancelled",
) -> None:
    effective = stop_event if stop_event is not None else active_stop_event()
    if effective is not None and effective.is_set():
        raise DownloadCancelled(reason)
    if seconds <= 0:
        return
    if effective is not None:
        if effective.wait(seconds):
            raise DownloadCancelled(reason)
    else:
        time.sleep(seconds)


class HostRateLimiter:
    """Per-host request pacing and circuit breaker for 403/429 responses."""

    def __init__(self, *, min_interval_s: float = 0.25) -> None:
        self.min_interval_s = min_interval_s
        self._lock = threading.Lock()
        self._last_request: dict[str, float] = {}
        self._failures: dict[str, int] = {}
        self._circuit_until: dict[str, float] = {}

    @staticmethod
    def _host_for_url(url: str) -> str:
        return urlsplit(url).netloc.casefold()

    def wait_for_slot(
        self,
        url: str,
        *,
        source_name: str = "http",
        stop_event: threading.Event | None = None,
        check_circuit: bool = True,
    ) -> None:
        effective_stop = (
            stop_event if stop_event is not None else active_stop_event()
        )
        if effective_stop is not None and effective_stop.is_set():
            raise DownloadCancelled("download cancelled")
        host = self._host_for_url(url)
        if not host:
            return
        with self._lock:
            now = time.monotonic()
            if check_circuit:
                until = self._circuit_until.get(host, 0.0)
                if now < until:
                    raise SourceUnavailable(
                        f"{source_name} host circuit open for {until - now:.1f}s"
                    )
            last = self._last_request.get(host, 0.0)
            scheduled = max(now, last + self.min_interval_s)
            wait_for = scheduled - now
            self._last_request[host] = scheduled
        if wait_for > 0:
            sleep_or_cancel(wait_for, effective_stop)

    def record_status(self, url: str, status_code: int) -> None:
        host = self._host_for_url(url)
        if not host:
            return
        with self._lock:
            if status_code in (403, 429):
                failures = self._failures.get(host, 0) + 1
                self._failures[host] = failures
                if failures >= 5:
                    self._circuit_until[host] = time.monotonic() + 60.0
                return
            if status_code < 400:
                self._failures[host] = 0
                self._circuit_until.pop(host, None)

    def reset(self) -> None:
        with self._lock:
            self._last_request.clear()
            self._failures.clear()
            self._circuit_until.clear()


_DEFAULT_LIMITER = HostRateLimiter()


def wait_for_host_slot(
    url: str,
    *,
    source_name: str = "http",
    stop_event: threading.Event | None = None,
    check_circuit: bool = True,
) -> None:
    _DEFAULT_LIMITER.wait_for_slot(
        url,
        source_name=source_name,
        stop_event=stop_event,
        check_circuit=check_circuit,
    )


def record_http_status(url: str, status_code: int) -> None:
    _DEFAULT_LIMITER.record_status(url, status_code)


__all__ = [
    "USER_AGENT",
    "DownloadCancelled",
    "HostRateLimiter",
    "TransferContext",
    "active_http_client",
    "active_pause_event",
    "active_stop_event",
    "active_transfer_context",
    "active_wanted_hashes",
    "borrow_http_client",
    "create_http_client",
    "move_transfer_hashes",
    "pop_transfer_hashes",
    "record_http_status",
    "sleep_or_cancel",
    "stash_transfer_hashes",
    "transfer_context",
    "wait_for_host_slot",
    "wait_if_paused",
]
