"""Rich console formatters and live progress display for CLI downloads."""

from __future__ import annotations

import threading
import time
from collections.abc import Callable
from types import TracebackType
from typing import TYPE_CHECKING

from rich.console import Console, Group
from rich.live import Live
from rich.progress import (
    BarColumn,
    DownloadColumn,
    Progress,
    SpinnerColumn,
    TaskID,
    TextColumn,
    TimeRemainingColumn,
    TransferSpeedColumn,
)
from rich.text import Text

from retrofetch.events import (
    CloudflareBlockEvent,
    DatLoadDoneEvent,
    DatLoadStartEvent,
    ExtractionDoneEvent,
    ExtractionStartEvent,
    GameBytesEvent,
    GameCancelledEvent,
    GameDoneEvent,
    GameFailedEvent,
    GameSkippedEvent,
    GameStageEvent,
    GameStartEvent,
    GameUnverifiedEvent,
    ProgressEvent,
    RateLimitEvent,
    SourceDeadEvent,
)

if TYPE_CHECKING:
    from typing import Self

_BYTES_REFRESH_INTERVAL = 1.0 / 8.0


def verbose_formatter(cons: Console) -> Callable[[ProgressEvent], None]:
    """Return an event callback that prints styled, markup-safe status lines."""

    def _on(event: ProgressEvent) -> None:
        if isinstance(event, GameStartEvent):
            cons.print(
                Text(f"-> Starting {event.game} from {event.source}", style="cyan")
            )
        elif isinstance(event, GameStageEvent):
            detail = f" ({event.detail})" if event.detail else ""
            cons.print(
                Text(f"... {event.game}: {event.stage}{detail}", style="dim")
            )
        elif isinstance(event, GameDoneEvent):
            sha1_str = f"{event.sha1[:8]}..." if event.sha1 else "sha1=?"
            cons.print(
                Text(
                    f"[OK] Acquired {event.game} ({event.size} bytes, {sha1_str})",
                    style="green",
                )
            )
        elif isinstance(event, GameUnverifiedEvent):
            detail = f" ({event.reason})" if event.reason else ""
            cons.print(
                Text(
                    f"[?] Unverified {event.game} from {event.source}{detail}",
                    style="yellow",
                )
            )
        elif isinstance(event, GameSkippedEvent):
            cons.print(
                Text(f"[SKIP] {event.game}: {event.reason}", style="dim")
            )
        elif isinstance(event, GameCancelledEvent):
            detail = f": {event.reason}" if event.reason else ""
            cons.print(Text(f"[CANCEL] {event.game}{detail}", style="yellow"))
        elif isinstance(event, GameFailedEvent):
            cons.print(Text(f"[X] Failed {event.game}: {event.reason}", style="red"))
        elif isinstance(event, SourceDeadEvent):
            cons.print(
                Text(f"! Source {event.source} dead: {event.reason}", style="yellow")
            )
        elif isinstance(event, RateLimitEvent):
            cons.print(
                Text(
                    f"! Rate-limited on {event.source}, retry in {event.retry_after}s",
                    style="yellow",
                )
            )
        elif isinstance(event, CloudflareBlockEvent):
            cons.print(
                Text(
                    f"! Cloudflare blocked {event.source} (status={event.status})",
                    style="yellow",
                )
            )
        elif isinstance(event, DatLoadStartEvent):
            cons.print(
                Text(
                    f"... Loading DAT for {event.console}: {event.dat_name}",
                    style="dim",
                )
            )
        elif isinstance(event, DatLoadDoneEvent):
            if event.detail:
                cons.print(Text(f"... {event.detail}", style="yellow"))
            else:
                cons.print(
                    Text(
                        f"... DAT loaded for {event.console}: "
                        f"{event.games_loaded} games",
                        style="dim",
                    )
                )
        elif isinstance(event, ExtractionStartEvent):
            cons.print(
                Text(
                    f"... Extracting {event.filename} ({event.format})",
                    style="dim",
                )
            )
        elif isinstance(event, ExtractionDoneEvent):
            cons.print(
                Text(f"... Extracted to {event.extracted_to}", style="dim")
            )

    return _on


class LiveDownloadDisplay:
    """Thread-safe Rich Live progress view for interactive CLI downloads."""

    def __init__(self, cons: Console, shortname: str, total_games: int) -> None:
        self._lock = threading.Lock()
        self._active = False
        self._last_bytes_refresh = 0.0
        self._shortname = shortname
        self._total_games = total_games
        self._verified = 0
        self._unverified = 0
        self._failed = 0
        self._skipped = 0
        self._cancelled = 0
        self._tasks: dict[str, TaskID] = {}
        self._progress = Progress(
            SpinnerColumn(),
            TextColumn(
                "{task.description}",
                style="progress.description",
                markup=False,
            ),
            BarColumn(bar_width=24),
            DownloadColumn(),
            TransferSpeedColumn(),
            TimeRemainingColumn(),
            console=cons,
            transient=False,
        )
        self._live = Live(
            self._render(),
            console=cons,
            refresh_per_second=8,
            transient=True,
        )

    def __enter__(self) -> Self:
        self._live.__enter__()
        with self._lock:
            self._active = True
            self._last_bytes_refresh = 0.0
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        with self._lock:
            self._active = False
        self._live.__exit__(exc_type, exc, tb)

    def _render(self) -> Group:
        completed = (
            self._verified
            + self._unverified
            + self._failed
            + self._skipped
            + self._cancelled
        )
        summary = Text()
        summary.append(f"{self._shortname} ", style="bold cyan")
        summary.append(f"({completed}/{self._total_games}) ", style="dim")
        summary.append(f"verified={self._verified} ", style="green")
        summary.append(f"unverified={self._unverified} ", style="yellow")
        summary.append(
            f"failed={self._failed}", style="red" if self._failed else "dim"
        )
        if self._skipped:
            summary.append(f" skipped={self._skipped}", style="dim")
        if self._cancelled:
            summary.append(f" cancelled={self._cancelled}", style="yellow")
        return Group(summary, self._progress)

    def _task_key(self, game: str, item_id: str | None) -> str:
        return item_id or game

    def _remove_task(self, key: str) -> None:
        task_id = self._tasks.pop(key, None)
        if task_id is not None:
            self._progress.remove_task(task_id)

    def on_event(self, event: ProgressEvent) -> None:
        with self._lock:
            if not self._active:
                return
            if isinstance(event, GameStartEvent):
                key = self._task_key(event.game, event.item_id)
                desc = f"{event.game} [{event.source}]"
                if key in self._tasks:
                    self._progress.update(self._tasks[key], description=desc)
                else:
                    self._tasks[key] = self._progress.add_task(desc, total=None)
            elif isinstance(event, GameStageEvent):
                key = self._task_key(event.game, event.item_id)
                task_id = self._tasks.get(key)
                if task_id is not None:
                    detail = f": {event.detail}" if event.detail else ""
                    self._progress.update(
                        task_id,
                        description=f"{event.game} ({event.stage}{detail})",
                    )
            elif isinstance(event, GameBytesEvent):
                key = self._task_key(event.game, event.item_id)
                task_id = self._tasks.get(key)
                created = False
                if task_id is None:
                    task_id = self._progress.add_task(
                        event.game, total=event.total or None
                    )
                    self._tasks[key] = task_id
                    created = True
                self._progress.update(
                    task_id,
                    completed=event.downloaded,
                    total=event.total if event.total > 0 else None,
                )
                now = time.monotonic()
                if not created and (
                    now - self._last_bytes_refresh < _BYTES_REFRESH_INTERVAL
                ):
                    return
                self._last_bytes_refresh = now
            elif isinstance(event, GameDoneEvent):
                self._verified += 1
                self._remove_task(self._task_key(event.game, event.item_id))
            elif isinstance(event, GameUnverifiedEvent):
                self._unverified += 1
                self._remove_task(self._task_key(event.game, event.item_id))
            elif isinstance(event, GameFailedEvent):
                self._failed += 1
                self._remove_task(self._task_key(event.game, event.item_id))
            elif isinstance(event, GameSkippedEvent):
                self._skipped += 1
                self._remove_task(self._task_key(event.game, event.item_id))
            elif isinstance(event, GameCancelledEvent):
                self._cancelled += 1
                self._remove_task(self._task_key(event.game, event.item_id))
            else:
                return
            self._live.update(self._render())
