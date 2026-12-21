"""Resumable HTTP streaming transfers and staged-file validation/finalization."""

from __future__ import annotations

import contextlib
import os
import re
import stat
import threading
from dataclasses import dataclass
from pathlib import Path

import httpx

from retrofetch.dat import FileHashes, StreamHasher, hash_file
from retrofetch.events import EventBus, GameBytesEvent, RateLimitEvent
from retrofetch.http import (
    USER_AGENT,
    DownloadCancelled,
    active_pause_event,
    active_stop_event,
    active_wanted_hashes,
    borrow_http_client,
    move_transfer_hashes,
    pop_transfer_hashes,
    record_http_status,
    stash_transfer_hashes,
    wait_for_host_slot,
    wait_if_paused,
)
from retrofetch.sanitize import sanitize_filename
from retrofetch.sources import DownloadCandidate, SourceUnavailable

_CONTENT_RANGE_RE = re.compile(
    r"^bytes\s+(?P<start>\d+)-(?P<end>\d+)/(?P<total>\d+|\*)$",
    re.IGNORECASE,
)


@dataclass(frozen=True)
class StreamDownloadResult:
    path: Path
    resumed: bool
    bytes_written: int
    sha1: str | None = None
    md5: str | None = None
    crc32: str | None = None


@dataclass(frozen=True)
class FinalizeResult:
    path: Path
    size: int
    sha1: str | None = None
    crc32: str | None = None
    md5: str | None = None


def validate_candidate_file(
    path: Path,
    candidate: DownloadCandidate,
    *,
    label: str = "staged torrent",
) -> FinalizeResult:
    """Validate one provider artifact without moving it."""
    source = Path(path)
    resolved = source.resolve(strict=True)
    info = source.lstat()
    if stat.S_ISLNK(info.st_mode) or (
        getattr(info, "st_file_attributes", 0)
        & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    ):
        raise SourceUnavailable(
            "candidate file is a link or reparse point", retryable=False
        )
    if not resolved.is_file():
        raise SourceUnavailable(
            "candidate payload is not a regular file", retryable=False
        )

    size = resolved.stat().st_size
    if candidate.expected_size is not None and size != candidate.expected_size:
        raise SourceUnavailable(
            f"{label} size mismatch: expected {candidate.expected_size}, got {size}",
            retryable=False,
        )

    expected_md5 = None
    if candidate.extra is not None:
        raw_md5 = candidate.extra.get("artifact_md5")
        expected_md5 = str(raw_md5).lower() if raw_md5 else None
    need_sha1 = bool(candidate.expected_sha1)
    need_crc32 = bool(candidate.expected_crc32)
    need_md5 = bool(expected_md5)
    actual_sha1: str | None = None
    actual_md5: str | None = None
    actual_crc32: str | None = None
    if need_sha1 or need_crc32 or need_md5:
        computed_sha1, computed_md5, computed_crc32 = hash_file(
            resolved,
            need_sha1=need_sha1,
            need_md5=need_md5,
            need_crc32=need_crc32,
        )
        actual_sha1 = computed_sha1 or None
        actual_md5 = computed_md5 or None
        actual_crc32 = computed_crc32 or None
    checks = (
        ("SHA1", candidate.expected_sha1, actual_sha1),
        ("CRC32", candidate.expected_crc32, actual_crc32),
        ("MD5", expected_md5, actual_md5),
    )
    for hash_label, expected, actual in checks:
        if expected and actual != expected.lower():
            raise SourceUnavailable(
                f"{label} {hash_label} mismatch", retryable=False
            )
    return FinalizeResult(
        path=resolved,
        size=size,
        sha1=actual_sha1,
        crc32=actual_crc32,
        md5=actual_md5,
    )


def finalize_staged_candidate(
    staged_path: Path,
    *,
    staging_root: Path,
    target_dir: Path,
    candidate: DownloadCandidate,
    label: str = "staged torrent",
) -> FinalizeResult:
    """Validate one staged payload and atomically promote it without clobbering."""
    root = Path(staging_root).resolve(strict=True)
    staged = Path(staged_path)
    resolved = staged.resolve(strict=True)
    if not resolved.is_relative_to(root):
        raise SourceUnavailable(
            f"{label} file escapes its private directory", retryable=False
        )
    validated = validate_candidate_file(staged, candidate, label=label)

    filename = Path(candidate.filename)
    if filename.name != candidate.filename:
        err_prefix = "torrent" if label == "staged torrent" else label
        raise SourceUnavailable(
            f"{err_prefix} filename contains a path", retryable=False
        )
    destination_root = Path(target_dir)
    destination_root.mkdir(parents=True, exist_ok=True)
    destination = destination_root / sanitize_filename(
        candidate.filename, str(destination_root)
    )
    if destination.exists() and destination.resolve() != resolved:
        raise SourceUnavailable(
            f"refusing to overwrite existing file: {destination.name}",
            retryable=False,
        )
    if destination.resolve(strict=False) != resolved:
        os.replace(resolved, destination)
        move_transfer_hashes(resolved, destination)
    if validated.sha1 or validated.md5 or validated.crc32:
        existing = pop_transfer_hashes(destination)
        base = existing[1] if existing is not None else FileHashes()
        merged = FileHashes(
            sha1=validated.sha1 or base.sha1,
            md5=validated.md5 or base.md5,
            crc32=validated.crc32 or base.crc32,
        )
        stash_transfer_hashes(destination, validated.size, merged)
    return FinalizeResult(
        path=destination,
        size=validated.size,
        sha1=validated.sha1,
        crc32=validated.crc32,
        md5=validated.md5,
    )


def _content_length(headers: httpx.Headers) -> int | None:
    raw = headers.get("Content-Length")
    if raw is None:
        return None
    try:
        return int(raw)
    except ValueError:
        return None


def _parse_content_range(
    header: str | None,
) -> tuple[int, int, int | None] | None:
    if not header:
        return None
    match = _CONTENT_RANGE_RE.match(header.strip())
    if not match:
        return None
    start = int(match.group("start"))
    end = int(match.group("end"))
    total_raw = match.group("total")
    total = None if total_raw == "*" else int(total_raw)
    if end < start or (total is not None and end >= total):
        return None
    return start, end, total


def stream_http_download(
    url: str,
    final_path: Path,
    *,
    event_bus: EventBus | None = None,
    event_game: str | None = None,
    timeout: float = 60.0,
    source_name: str = "http",
    expected_size: int | None = None,
    stop_event: threading.Event | None = None,
    client: httpx.Client | None = None,
    pause_event: threading.Event | None = None,
    need_sha1: bool = False,
    need_md5: bool = False,
    need_crc32: bool = False,
) -> StreamDownloadResult:
    """Stream an HTTP URL through a .part file and atomically replace final."""
    effective_stop = (
        stop_event if stop_event is not None else active_stop_event()
    )
    effective_pause = (
        pause_event if pause_event is not None else active_pause_event()
    )
    if effective_stop is not None and effective_stop.is_set():
        raise DownloadCancelled("download cancelled")
    wait_if_paused(effective_pause, effective_stop)

    if not (need_sha1 or need_md5 or need_crc32):
        wanted = active_wanted_hashes()
        if wanted is not None:
            need_sha1, need_md5, need_crc32 = (
                bool(wanted[0]),
                bool(wanted[1]),
                bool(wanted[2]),
            )

    final = Path(final_path)
    final.parent.mkdir(parents=True, exist_ok=True)
    part = final.with_suffix(final.suffix + ".part")

    downloaded = 0
    resumed = False
    expected_total: int | None = None
    computed_hashes: FileHashes | None = None

    try:
        for attempt_416 in range(2):
            if effective_stop is not None and effective_stop.is_set():
                raise DownloadCancelled("download cancelled")
            wait_if_paused(effective_pause, effective_stop)
            resume_from = part.stat().st_size if part.exists() else 0
            supports_range = False
            remote_size: int | None = expected_size
            retry_after_416 = False
            expected_total = None
            computed_hashes = None

            client_cm = (
                contextlib.nullcontext(client)
                if client is not None
                else borrow_http_client(timeout=timeout)
            )
            with client_cm as active_client:
                if resume_from:
                    try:
                        wait_for_host_slot(
                            url,
                            source_name=source_name,
                            stop_event=effective_stop,
                        )
                        head = active_client.head(
                            url,
                            headers={"User-Agent": USER_AGENT},
                            timeout=timeout,
                        )
                        record_http_status(url, head.status_code)
                        if head.status_code < 400:
                            accept_ranges = head.headers.get("Accept-Ranges", "")
                            supports_range = "bytes" in accept_ranges.lower()
                            remote_size = (
                                _content_length(head.headers) or remote_size
                            )
                    except httpx.HTTPError:
                        supports_range = False

                    if remote_size is not None and resume_from > remote_size:
                        part.unlink(missing_ok=True)
                        resume_from = 0

                headers: dict[str, str] = {"User-Agent": USER_AGENT}
                mode = "wb"
                downloaded = 0
                resumed = False
                range_requested = False
                if resume_from and supports_range:
                    headers["Range"] = f"bytes={resume_from}-"
                    mode = "ab"
                    downloaded = resume_from
                    resumed = True
                    range_requested = True

                wait_for_host_slot(
                    url, source_name=source_name, stop_event=effective_stop
                )
                with active_client.stream(
                    "GET", url, headers=headers, timeout=timeout
                ) as resp:
                    record_http_status(url, resp.status_code)
                    retry_after_s: float | None = None
                    if resp.status_code == 429:
                        retry_after = resp.headers.get("Retry-After")
                        try:
                            retry_after_s = (
                                float(retry_after) if retry_after else 60.0
                            )
                        except ValueError:
                            retry_after_s = 60.0
                        if event_bus is not None:
                            event_bus.publish(
                                RateLimitEvent(
                                    source=source_name,
                                    retry_after=retry_after_s,
                                )
                            )
                    if (
                        resp.status_code == 416
                        and range_requested
                        and attempt_416 == 0
                    ):
                        part.unlink(missing_ok=True)
                        retry_after_416 = True
                    else:
                        range_total: int | None = None
                        if resp.status_code == 200 and range_requested:
                            mode = "wb"
                            downloaded = 0
                            resumed = False
                        elif resp.status_code == 206 and range_requested:
                            parsed_range = _parse_content_range(
                                resp.headers.get("Content-Range")
                            )
                            if (
                                parsed_range is None
                                or parsed_range[0] != resume_from
                            ):
                                raise SourceUnavailable(
                                    f"{source_name} returned invalid Content-Range for resume",
                                    retryable=False,
                                )
                            range_total = parsed_range[2]
                            resumed = True
                        elif resp.status_code != 200:
                            raise SourceUnavailable(
                                f"{source_name} HTTP {resp.status_code}",
                                retryable=resp.status_code in (408, 429)
                                or resp.status_code >= 500,
                                retry_after=retry_after_s,
                            )

                        content_type = resp.headers.get("Content-Type", "")
                        if "text/html" in content_type.lower() and final.suffix.lower() not in (
                            ".html",
                            ".htm",
                        ):
                            raise SourceUnavailable(
                                f"{source_name} returned HTML page instead of file content",
                                retryable=False,
                            )

                        content_length = _content_length(resp.headers)
                        if resp.status_code == 206:
                            expected_total = (
                                range_total
                                if range_total is not None
                                else (
                                    resume_from + content_length
                                    if content_length is not None
                                    else None
                                )
                            )
                            total = expected_total or remote_size
                        else:
                            expected_total = content_length
                            total = content_length or remote_size
                            if (
                                total is not None
                                and part.exists()
                                and part.stat().st_size > total
                            ):
                                part.unlink(missing_ok=True)

                        compute_hashes = (not resumed) and (
                            need_sha1 or need_md5 or need_crc32
                        )
                        hasher = (
                            StreamHasher(
                                need_sha1=need_sha1,
                                need_md5=need_md5,
                                need_crc32=need_crc32,
                            )
                            if compute_hashes
                            else None
                        )

                        with open(part, mode) as fh:
                            for chunk in resp.iter_bytes(chunk_size=65536):
                                if (
                                    effective_stop is not None
                                    and effective_stop.is_set()
                                ):
                                    raise DownloadCancelled(
                                        "download cancelled"
                                    )
                                wait_if_paused(effective_pause, effective_stop)
                                if not chunk:
                                    continue
                                fh.write(chunk)
                                if hasher is not None:
                                    hasher.update(chunk)
                                downloaded += len(chunk)
                                if event_bus is not None:
                                    event_bus.publish(
                                        GameBytesEvent(
                                            game=event_game or final.name,
                                            downloaded=downloaded,
                                            total=total or 0,
                                        )
                                    )
                        if hasher is not None:
                            computed_hashes = hasher.finish()
            if not retry_after_416:
                break
    except SourceUnavailable:
        raise
    except httpx.HTTPError as exc:
        raise SourceUnavailable(
            f"{source_name} download error: {exc}"
        ) from exc
    except OSError as exc:
        raise SourceUnavailable(
            f"{source_name} file write error: {exc}", retryable=False
        ) from exc

    if effective_stop is not None and effective_stop.is_set():
        raise DownloadCancelled("download cancelled")

    if (
        expected_total is not None
        and expected_total > 0
        and downloaded != expected_total
    ):
        raise SourceUnavailable(
            f"{source_name} incomplete download: got {downloaded} of {expected_total} bytes"
        )

    try:
        os.replace(part, final)
    except OSError as exc:
        raise SourceUnavailable(
            f"{source_name} atomic replace failed: {exc}", retryable=False
        ) from exc

    out_sha1 = (
        (computed_hashes.sha1 or None) if computed_hashes is not None else None
    )
    out_md5 = (
        (computed_hashes.md5 or None) if computed_hashes is not None else None
    )
    out_crc32 = (
        (computed_hashes.crc32 or None)
        if computed_hashes is not None
        else None
    )
    if not resumed and computed_hashes is not None and not computed_hashes.is_empty:
        stash_transfer_hashes(final, downloaded, computed_hashes)
    return StreamDownloadResult(
        path=final,
        resumed=resumed,
        bytes_written=downloaded,
        sha1=out_sha1,
        md5=out_md5,
        crc32=out_crc32,
    )


__all__ = [
    "FinalizeResult",
    "StreamDownloadResult",
    "finalize_staged_candidate",
    "stream_http_download",
    "validate_candidate_file",
]
