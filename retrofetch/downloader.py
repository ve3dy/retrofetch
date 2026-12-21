"""Game download orchestration, verification, extraction, and state recording."""

from __future__ import annotations

import logging
import stat
import threading
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import httpx

from retrofetch.dat import (
    FileHashes,
    GameEntry,
    Rom,
    VerifyResult,
    hash_file,
    verify_file,
    verify_zip_member,
)
from retrofetch.events import (
    EventBus,
    GameBytesEvent,
    GameCancelledEvent,
    GameDoneEvent,
    GameSkippedEvent,
    GameUnverifiedEvent,
    ProgressEvent,
)
from retrofetch.extractor import ExtractionError, extract_archive, is_archive
from retrofetch.http import (
    USER_AGENT,
    DownloadCancelled,
    active_http_client,
    active_pause_event,
    active_stop_event,
    create_http_client,
    pop_transfer_hashes,
    sleep_or_cancel,
    transfer_context,
    wait_if_paused,
)
from retrofetch.sources import DownloadCandidate, DownloadSource, SourceUnavailable
from retrofetch.state import GameAttempt, State, update_game
from retrofetch.state import GameEntry as StateGameEntry
from retrofetch.transfer import (
    FinalizeResult,
    StreamDownloadResult,
    finalize_staged_candidate,
    stream_http_download,
    validate_candidate_file,
)

logger = logging.getLogger(__name__)

MAX_ATTEMPTS_PER_SOURCE = 3
_PRIMARY_LAUNCH_SUFFIXES = (".m3u", ".cue", ".gdi", ".chd", ".iso", ".rvz", ".nsp", ".xci")


@dataclass
class DownloadResult:
    status: str
    filename: str | None = None
    source: str | None = None
    reason: str | None = None


def _select_primary_extracted(extracted: list[Path]) -> Path:
    for suffix in _PRIMARY_LAUNCH_SUFFIXES:
        for path in extracted:
            if path.suffix.lower() == suffix:
                return path
    return extracted[0]


def _rom_for_verification(game: GameEntry, filename: str) -> Rom | None:
    for rom in game.roms:
        if rom.name == filename:
            return rom
    return game.roms[0] if game.roms else None


def _record_attempt(
    state: State, game_title: str, source_name: str, result: str, item_id: str | None = None
) -> None:
    attempt = GameAttempt(
        source=source_name, result=result, ts=datetime.now(timezone.utc).isoformat()
    )
    for g in state.games:
        if (item_id is not None and g.item_id == item_id) or (
            item_id is None and g.title == game_title
        ):
            g.attempts.append(attempt)
            return
    update_game(state, game_title, status="pending", attempts=[attempt], item_id=item_id)


def _recorded_file_matches(entry: StateGameEntry, target_dir: Path) -> bool:
    if not entry.filename:
        return False
    root = Path(target_dir).resolve(strict=False)
    candidate = Path(target_dir) / entry.filename
    try:
        info = candidate.lstat()
        resolved = candidate.resolve(strict=True)
    except OSError:
        return False
    is_reparse = bool(
        getattr(info, "st_file_attributes", 0)
        & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    )
    if (
        stat.S_ISLNK(info.st_mode)
        or is_reparse
        or not resolved.is_relative_to(root)
        or not resolved.is_file()
    ):
        return False
    if entry.size_bytes is not None and resolved.stat().st_size != entry.size_bytes:
        return False
    if not entry.sha1 and not entry.crc32:
        return True
    computed_sha1, _, computed_crc32 = hash_file(
        resolved, need_sha1=bool(entry.sha1), need_md5=False, need_crc32=bool(entry.crc32)
    )
    return (not entry.sha1 or computed_sha1 == entry.sha1.lower()) and (
        not entry.crc32 or computed_crc32 == entry.crc32.lower()
    )


def _acquired_filename(state: State, game_title: str, target_dir: Path) -> str | None:
    for entry in state.games:
        acquired = entry.outcome == "acquired" or entry.status in {"acquired", "unverified"}
        if (
            entry.title == game_title
            and acquired
            and entry.filename
            and _recorded_file_matches(entry, target_dir)
        ):
            return entry.filename
    return None


def skip_if_acquired(
    state: State,
    game_title: str,
    target_dir: Path,
    *,
    event_bus: EventBus | None = None,
    item_id: str | None = None,
) -> DownloadResult | None:
    filename = _acquired_filename(state, game_title, target_dir)
    if filename is None:
        return None
    if event_bus is not None:
        event_bus.publish(
            GameSkippedEvent(
                game=game_title, reason="already acquired", filename=filename, item_id=item_id
            )
        )
    return DownloadResult(status="skipped", filename=filename, reason="already acquired")


def _verify_downloaded(downloaded: Path, rom: Rom) -> tuple[str, str | None, VerifyResult | None]:
    stashed = pop_transfer_hashes(downloaded)
    if is_archive(downloaded):
        if downloaded.suffix.lower() == ".zip":
            return verify_zip_member(downloaded, rom)
        return ("unverified", f"archive verification unsupported for {downloaded.suffix}", None)
    precomputed: FileHashes | None = None
    if stashed is not None:
        stashed_size, stashed_hashes = stashed
        try:
            actual_size = downloaded.stat().st_size
        except OSError:
            actual_size = -1
        if actual_size == stashed_size and stashed_hashes.matches_requirements(rom):
            precomputed = stashed_hashes
    result = verify_file(downloaded, rom, precomputed_hashes=precomputed)
    if result.matched:
        return ("verified", None, result)
    return ("failed", result.reason or "hash mismatch", result)


def _maybe_extract(
    downloaded: Path, target_dir: Path, *, extract_archives: bool, expected_size: int | None
) -> tuple[str, int | None, bool]:
    final_filename = downloaded.name
    actual_size = downloaded.stat().st_size if downloaded.is_file() else expected_size
    if not (extract_archives and is_archive(downloaded)):
        return final_filename, actual_size, False
    extracted = extract_archive(downloaded, target_dir)
    try:
        downloaded.unlink()
    except OSError:
        pass
    primary = _select_primary_extracted(extracted)
    return primary.name, primary.stat().st_size, True


def _check_verification(
    downloaded: Path, game: GameEntry | None, verification_available: bool
) -> tuple[str, str | None, VerifyResult | None]:
    if not verification_available:
        return ("unverified", "DAT not available; download is unverified", None)
    if game is None:
        return ("unverified", "DAT entry not found; download is unverified", None)
    rom = _rom_for_verification(game, downloaded.name)
    if rom is None or not (rom.sha1 or rom.crc32 or rom.md5):
        return ("unverified", "DAT hash not available; download is unverified", None)
    return _verify_downloaded(downloaded, rom)


def download_game(
    source: DownloadSource,
    candidate: DownloadCandidate,
    target_dir: Path,
    game: GameEntry | None,
    game_title: str,
    state: State,
    *,
    console: str,
    event_bus: EventBus | None = None,
    extract_archives: bool = False,
    verification_available: bool = True,
    state_lock: threading.Lock | None = None,
    item_id: str | None = None,
    stop_event: threading.Event | None = None,
    pause_event: threading.Event | None = None,
) -> DownloadResult:
    _ = console
    target_dir = Path(target_dir)
    target_dir.mkdir(parents=True, exist_ok=True)

    def _with_lock(fn: Any) -> Any:
        if state_lock is None:
            return fn()
        with state_lock:
            return fn()

    def record_attempt(result: str) -> None:
        _with_lock(lambda: _record_attempt(state, game_title, source.name, result, item_id))

    def update_status(status: str, **kwargs: object) -> None:
        kwargs["item_id"] = item_id
        _with_lock(lambda: update_game(state, game_title, status=status, **kwargs))

    def cancel(reason: str) -> DownloadResult:
        record_attempt(f"cancelled: {reason}")
        update_status(
            "cancelled", source=source.name, provider=source.name,
            phase="terminal", outcome="cancelled", verification="not_applicable",
        )
        if event_bus is not None:
            event_bus.publish(GameCancelledEvent(game_title, reason, item_id))
        return DownloadResult(status="cancelled", source=source.name, reason=reason)

    skipped: DownloadResult | None = _with_lock(
        lambda: skip_if_acquired(
            state, game_title, target_dir, event_bus=event_bus, item_id=item_id
        )
    )
    if skipped is not None:
        return skipped

    source_bus = EventBus() if event_bus is not None else None
    subscription = None
    if source_bus is not None and event_bus is not None:

        def forward(event: ProgressEvent) -> None:
            event_bus.publish(
                replace(event, game=game_title, item_id=item_id)
                if isinstance(event, GameBytesEvent)
                else event
            )

        subscription = source_bus.subscribe(forward)

    wanted_rom = (
        _rom_for_verification(game, candidate.filename)
        if verification_available and game is not None and not is_archive(Path(candidate.filename))
        else None
    )
    wanted_hashes = (
        (bool(wanted_rom.sha1), bool(wanted_rom.md5), bool(wanted_rom.crc32))
        if wanted_rom is not None and (wanted_rom.sha1 or wanted_rom.md5 or wanted_rom.crc32)
        else None
    )
    ctx_kwargs: dict[str, Any] = {"wanted_hashes": wanted_hashes, "new_hash_scope": True}
    if stop_event is not None:
        ctx_kwargs["stop_event"] = stop_event
    if pause_event is not None:
        ctx_kwargs["pause_event"] = pause_event

    try:
        with transfer_context(**ctx_kwargs):
            last_reason: str | None = None
            try:
                for attempt_num in range(1, MAX_ATTEMPTS_PER_SOURCE + 1):
                    if stop_event is not None and stop_event.is_set():
                        return cancel("download cancelled")
                    try:
                        wait_if_paused(pause_event, stop_event)
                        downloaded = source.download(candidate, target_dir, event_bus=source_bus)
                    except DownloadCancelled:
                        raise
                    except SourceUnavailable as exc:
                        last_reason = str(exc)
                        logger.warning(
                            "download attempt %s/%s failed for %s via %s: %s",
                            attempt_num, MAX_ATTEMPTS_PER_SOURCE, game_title, source.name, exc,
                        )
                        record_attempt(f"download_failed: {exc}")
                        if not exc.retryable:
                            break
                        if attempt_num < MAX_ATTEMPTS_PER_SOURCE:
                            delay = (
                                min(exc.retry_after, 60.0)
                                if exc.retry_after is not None
                                else min(2 ** (attempt_num - 1), 5)
                            )
                            sleep_or_cancel(delay, stop_event)
                        continue
                    except Exception as exc:  # noqa: BLE001
                        last_reason = f"unexpected: {exc}"
                        # Keep credential-bearing exception text and chains out of logs.
                        logger.error(
                            "unexpected download error for %s: %s", game_title, type(exc).__name__
                        )
                        record_attempt(last_reason)
                        if attempt_num < MAX_ATTEMPTS_PER_SOURCE:
                            sleep_or_cancel(min(attempt_num, 3), stop_event)
                        continue

                    verification_status, verify_reason, verify_result = _check_verification(
                        downloaded, game, verification_available
                    )
                    if verification_status == "failed":
                        last_reason = verify_reason or "hash mismatch"
                        logger.warning(
                            "verify failed for %s attempt %s: %s",
                            game_title, attempt_num, last_reason,
                        )
                        record_attempt(f"verify_failed: {last_reason}")
                        try:
                            downloaded.unlink()
                        except OSError:
                            pass
                        if (
                            candidate.expected_sha1
                            and verify_result is not None
                            and verify_result.computed_sha1
                            and verify_result.computed_sha1.lower()
                            == candidate.expected_sha1.lower()
                        ):
                            break
                        continue

                    try:
                        final_filename, actual_size, extracted_files = _maybe_extract(
                            downloaded,
                            target_dir,
                            extract_archives=extract_archives,
                            expected_size=candidate.expected_size,
                        )
                    except ExtractionError as exc:
                        last_reason = f"extract_failed: {exc}"
                        record_attempt(last_reason)
                        continue

                    is_unverified = verification_status == "unverified"
                    use_computed = (
                        not is_unverified
                        and verify_result is not None
                        and (extracted_files or not is_archive(downloaded))
                    )
                    recorded_sha1 = candidate.expected_sha1 or (
                        verify_result.computed_sha1 if use_computed and verify_result and verify_result.computed_sha1 else None
                    )
                    recorded_crc32 = candidate.expected_crc32 or (
                        verify_result.computed_crc32 if use_computed and verify_result and verify_result.computed_crc32 else None
                    )
                    record_attempt(
                        f"unverified: {verify_reason or 'not verified'}" if is_unverified else "success"
                    )
                    final_status = "unverified" if is_unverified else "acquired"
                    update_status(
                        final_status,
                        source=source.name, provider=source.name, filename=final_filename,
                        sha1=recorded_sha1, crc32=recorded_crc32,
                        size_bytes=actual_size, completed_bytes=actual_size or 0,
                        final_path=str(target_dir / final_filename),
                        phase="terminal", outcome="acquired",
                        verification="unverified" if is_unverified else "verified",
                    )
                    if event_bus is not None:
                        event: ProgressEvent = (
                            GameUnverifiedEvent(
                                game=game_title, source=source.name, reason=verify_reason, item_id=item_id
                            )
                            if is_unverified
                            else GameDoneEvent(
                                game=game_title, source=source.name, size=actual_size or 0,
                                sha1=recorded_sha1, item_id=item_id,
                            )
                        )
                        event_bus.publish(event)
                    return DownloadResult(
                        status=final_status, filename=final_filename,
                        source=source.name, reason=verify_reason if is_unverified else None,
                    )
            except DownloadCancelled as exc:
                return cancel(str(exc))

            update_status(
                "failed", source=source.name, provider=source.name,
                phase="terminal", outcome="failed", verification="not_applicable",
            )
            return DownloadResult(
                status="failed", source=source.name, reason=last_reason or "exhausted attempts"
            )
    finally:
        if source_bus is not None and subscription is not None:
            source_bus.unsubscribe(subscription)


__all__ = [
    "MAX_ATTEMPTS_PER_SOURCE", "USER_AGENT", "DownloadCancelled", "DownloadResult",
    "FinalizeResult", "StreamDownloadResult", "active_http_client", "active_pause_event",
    "active_stop_event", "create_http_client", "download_game", "finalize_staged_candidate",
    "httpx", "skip_if_acquired", "sleep_or_cancel", "stream_http_download",
    "validate_candidate_file", "wait_if_paused",
]
