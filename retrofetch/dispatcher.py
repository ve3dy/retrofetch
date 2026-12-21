from __future__ import annotations

import hashlib
import logging
import threading
from contextlib import AbstractContextManager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx

from retrofetch.dat import GameEntry
from retrofetch.downloader import (
    DownloadResult,
    download_game,
    skip_if_acquired,
)
from retrofetch.events import (
    CloudflareBlockEvent,
    EventBus,
    GameCancelledEvent,
    GameFailedEvent,
    GameStartEvent,
    SourceDeadEvent,
)
from retrofetch.http import TransferContext, transfer_context
from retrofetch.sources import (
    DownloadCancelled,
    DownloadCandidate,
    DownloadSource,
    SourceAdapter,
    SourceUnavailable,
)
from retrofetch.sources._cloudflare_base import is_dead as is_source_dead
from retrofetch.sources.registry import (
    SourceFactory,
    download_source_factories,
    instantiate_source,
    is_torrent_source,
)
from retrofetch.state import State
from retrofetch.torrent import (
    PreparedTorrent,
    TorrentCoordinator,
    TorrentTransferSource,
)

_log = logging.getLogger(__name__)

_SOURCE_FACTORIES: dict[str, SourceFactory] = download_source_factories()


def item_id_for(console: str, title: str) -> str:
    return hashlib.sha1(
        f"{console}\0{title}".encode(), usedforsecurity=False
    ).hexdigest()


@dataclass(frozen=True)
class DeferredTorrentAttempt:
    source_index: int
    source_name: str
    candidate: DownloadCandidate
    attempts_summary: tuple[str, ...]
    item_id: str


class SourceDispatcher:
    def __init__(
        self,
        console_entry: dict[str, Any],
        source_names: list[str],
        allow_torrent: bool = True,
        torrent_coordinator: TorrentCoordinator | None = None,
        *,
        stop_event: threading.Event | None = None,
        pause_event: threading.Event | None = None,
        shared_caches: dict[Any, Any] | None = None,
        shared_cache_lock: threading.Lock | None = None,
        http_client: httpx.Client | None = None,
    ):
        self.console_entry = console_entry
        self.source_names = source_names
        self.allow_torrent = allow_torrent
        self.torrent_coordinator = torrent_coordinator
        self.stop_event: threading.Event | None = stop_event
        self.pause_event: threading.Event | None = pause_event
        self.shared_caches: dict[Any, Any] | None = shared_caches
        self._shared_cache_lock: threading.Lock | None = shared_cache_lock
        self.http_client: httpx.Client | None = http_client
        self._instances: dict[str, SourceAdapter] = {}

    def close(self) -> None:
        for instance in self._instances.values():
            close_fn = getattr(instance, "close", None)
            if callable(close_fn):
                try:
                    close_fn()
                except OSError as exc:
                    _log.debug("failed to close source (%s)", type(exc).__name__)
        self._instances.clear()

    def _transfer_scope(self) -> AbstractContextManager[TransferContext]:
        kwargs: dict[str, Any] = {}
        if self.http_client is not None:
            kwargs["http_client"] = self.http_client
        if self.stop_event is not None:
            kwargs["stop_event"] = self.stop_event
        if self.pause_event is not None:
            kwargs["pause_event"] = self.pause_event
        return transfer_context(**kwargs)

    def _get_source(self, source_name: str) -> SourceAdapter | None:
        if source_name in self._instances:
            return self._instances[source_name]
        factory = _SOURCE_FACTORIES.get(source_name)
        if factory is None:
            _log.warning("unknown source %s; skipping", source_name)
            return None
        instance = instantiate_source(
            factory,
            self.console_entry,
            source_name=source_name,
            allow_torrent=self.allow_torrent,
        )
        bind_cache = getattr(instance, "bind_shared_cache", None)
        if callable(bind_cache) and self.shared_caches is not None:
            if self._shared_cache_lock is not None:
                with self._shared_cache_lock:
                    bind_cache(self.shared_caches)
            else:
                bind_cache(self.shared_caches)
        self._instances[source_name] = instance
        return instance

    def dispatch_download(
        self,
        game_title: str,
        game: GameEntry | None,
        target_dir: Path,
        region_priority: list[str],
        state: State,
        *,
        console: str,
        event_bus: EventBus | None = None,
        extract_archives: bool = False,
        verification_available: bool = True,
        state_lock: threading.Lock | None = None,
    ) -> DownloadResult:
        result = self._dispatch_download(
            game_title,
            game,
            target_dir,
            region_priority,
            state,
            console=console,
            event_bus=event_bus,
            extract_archives=extract_archives,
            verification_available=verification_available,
            state_lock=state_lock,
            defer_torrent=False,
        )
        assert isinstance(result, DownloadResult)
        return result

    def dispatch_until_torrent(
        self,
        game_title: str,
        game: GameEntry | None,
        target_dir: Path,
        region_priority: list[str],
        state: State,
        *,
        console: str,
        event_bus: EventBus | None = None,
        extract_archives: bool = False,
        verification_available: bool = True,
        state_lock: threading.Lock | None = None,
    ) -> DownloadResult | DeferredTorrentAttempt:
        return self._dispatch_download(
            game_title,
            game,
            target_dir,
            region_priority,
            state,
            console=console,
            event_bus=event_bus,
            extract_archives=extract_archives,
            verification_available=verification_available,
            state_lock=state_lock,
            defer_torrent=True,
        )

    def resume_download(
        self,
        deferred: DeferredTorrentAttempt,
        *,
        prepared: PreparedTorrent | None,
        transfer_error: Exception | None,
        game_title: str,
        game: GameEntry | None,
        target_dir: Path,
        region_priority: list[str],
        state: State,
        console: str,
        event_bus: EventBus | None = None,
        extract_archives: bool = False,
        verification_available: bool = True,
        state_lock: threading.Lock | None = None,
    ) -> DownloadResult:
        if self.torrent_coordinator is None:
            raise RuntimeError("torrent coordinator is unavailable")
        source = TorrentTransferSource(
            self.torrent_coordinator,
            source_name=deferred.source_name,
            game_title=game_title,
            item_id=deferred.item_id,
            state=state,
            state_lock=state_lock,
            prepared=prepared,
            transfer_error=transfer_error,
        )
        with self._transfer_scope():
            result = download_game(
                source=source,
                candidate=deferred.candidate,
                target_dir=target_dir,
                game=game,
                game_title=game_title,
                state=state,
                console=console,
                event_bus=event_bus,
                extract_archives=extract_archives,
                verification_available=verification_available,
                state_lock=state_lock,
                item_id=deferred.item_id,
                stop_event=self.stop_event,
                pause_event=self.pause_event,
            )
            attempts = list(deferred.attempts_summary)
            if result.status in ("acquired", "skipped", "unverified", "cancelled"):
                result.reason = ";".join(
                    attempts + [f"{deferred.source_name}:{result.status}"]
                )
                return result
            attempts.append(
                f"{deferred.source_name}:{result.reason or result.status}"
            )
            resumed = self._dispatch_download(
                game_title,
                game,
                target_dir,
                region_priority,
                state,
                console=console,
                event_bus=event_bus,
                extract_archives=extract_archives,
                verification_available=verification_available,
                state_lock=state_lock,
                defer_torrent=False,
                start_index=deferred.source_index + 1,
                attempts_summary=attempts,
                check_acquired=False,
            )
            assert isinstance(resumed, DownloadResult)
            return resumed

    def _dispatch_download(
        self,
        game_title: str,
        game: GameEntry | None,
        target_dir: Path,
        region_priority: list[str],
        state: State,
        *,
        console: str,
        event_bus: EventBus | None,
        extract_archives: bool,
        verification_available: bool,
        state_lock: threading.Lock | None,
        defer_torrent: bool,
        start_index: int = 0,
        attempts_summary: list[str] | None = None,
        check_acquired: bool = True,
    ) -> DownloadResult | DeferredTorrentAttempt:
        item_id = item_id_for(console, game_title)
        if check_acquired:
            if state_lock is None:
                skipped = skip_if_acquired(
                    state,
                    game_title,
                    target_dir,
                    event_bus=event_bus,
                    item_id=item_id,
                )
            else:
                with state_lock:
                    skipped = skip_if_acquired(
                        state,
                        game_title,
                        target_dir,
                        event_bus=event_bus,
                        item_id=item_id,
                    )
            if skipped is not None:
                return skipped
        attempts = list(attempts_summary or [])
        published_dead_sources: set[str] = set()
        with self._transfer_scope():
            for source_index in range(start_index, len(self.source_names)):
                if self.stop_event is not None and self.stop_event.is_set():
                    if event_bus is not None:
                        event_bus.publish(
                            GameCancelledEvent(
                                game_title, "download cancelled", item_id
                            )
                        )
                    return DownloadResult(
                        status="cancelled",
                        reason="download cancelled",
                    )
                source_name = self.source_names[source_index]
                if event_bus is not None:
                    event_bus.publish(
                        GameStartEvent(
                            game=game_title,
                            source=source_name,
                            console=console,
                            item_id=item_id,
                        )
                    )
                if not self.allow_torrent and is_torrent_source(source_name):
                    attempts.append(f"{source_name}:skipped_no_torrent")
                    continue
                if is_source_dead(source_name):
                    attempts.append(f"{source_name}:dead")
                    if (
                        event_bus is not None
                        and source_name not in published_dead_sources
                    ):
                        event_bus.publish(
                            SourceDeadEvent(
                                source=source_name,
                                reason="marked dead for session",
                            )
                        )
                        published_dead_sources.add(source_name)
                    continue
                source = self._get_source(source_name)
                if source is None:
                    attempts.append(f"{source_name}:unsupported")
                    continue
                try:
                    candidate: DownloadCandidate | None = (
                        source.find_url_for_game(game_title, region_priority)
                    )
                except DownloadCancelled as exc:
                    reason = str(exc)
                    if event_bus is not None:
                        event_bus.publish(
                            GameCancelledEvent(game_title, reason, item_id)
                        )
                    return DownloadResult(
                        status="cancelled",
                        source=source_name,
                        reason=reason,
                    )
                except SourceUnavailable as exc:
                    _log.info(
                        "%s find failed for %s: %s", source_name, game_title, exc
                    )
                    attempts.append(f"{source_name}:find_failed({exc})")
                    continue
                if candidate is None:
                    attempts.append(f"{source_name}:no_match")
                    continue
                download_source: DownloadSource = source
                is_torrent = (
                    candidate.transport == "torrent"
                    or (candidate.extra or {}).get("transport") == "torrent"
                )
                if is_torrent:
                    if self.torrent_coordinator is None:
                        attempts.append(
                            f"{source_name}:qBittorrent_setup_required"
                        )
                        continue
                    if defer_torrent:
                        return DeferredTorrentAttempt(
                            source_index=source_index,
                            source_name=source_name,
                            candidate=candidate,
                            attempts_summary=tuple(attempts),
                            item_id=item_id,
                        )
                    download_source = TorrentTransferSource(
                        self.torrent_coordinator,
                        source_name=source_name,
                        game_title=game_title,
                        item_id=item_id,
                        state=state,
                        state_lock=state_lock,
                    )
                result = download_game(
                    source=download_source,
                    candidate=candidate,
                    target_dir=target_dir,
                    game=game,
                    game_title=game_title,
                    state=state,
                    console=console,
                    event_bus=event_bus,
                    extract_archives=extract_archives,
                    verification_available=verification_available,
                    state_lock=state_lock,
                    item_id=item_id,
                    stop_event=self.stop_event,
                    pause_event=self.pause_event,
                )
                if (
                    event_bus is not None
                    and result.reason
                    and "cloudflare" in result.reason.lower()
                ):
                    event_bus.publish(
                        CloudflareBlockEvent(source=source_name, status=0)
                    )
                if result.status in (
                    "acquired",
                    "skipped",
                    "unverified",
                    "cancelled",
                ):
                    result.reason = ";".join(
                        attempts + [f"{source_name}:{result.status}"]
                    )
                    return result
                attempts.append(
                    f"{source_name}:{result.reason or result.status}"
                )
        final_reason = "; ".join(attempts) or "no sources configured"
        final_reason = (
            f"No downloadable file found. {final_reason}. "
            "Use a supported lawful source or your own game dump."
        )
        if event_bus is not None:
            event_bus.publish(
                GameFailedEvent(game=game_title, reason=final_reason, item_id=item_id)
            )
        return DownloadResult(
            status="failed",
            reason=final_reason,
        )
