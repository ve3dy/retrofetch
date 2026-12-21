"""Application-owned configuration, selections and background download lifecycle.

Quit requests cooperative cancellation and waits up to eight seconds for actual
resource cleanup. Leaving a screen never cancels a download.
"""

from __future__ import annotations

import asyncio as _asyncio
import threading
from collections.abc import Iterable
from pathlib import Path
from typing import Any, ClassVar

from ruamel.yaml.comments import CommentedMap
from ruamel.yaml.error import YAMLError
from textual.app import App  # pyright: ignore[reportMissingImports]
from textual.binding import Binding, BindingType
from textual.timer import Timer  # pyright: ignore[reportMissingImports]

from retrofetch.config import (
    Config,
    ConfigError,
    ConsoleOverride,
    load_config,
    load_overrides,
    load_yaml_rt,
    save_overrides,
)
from retrofetch.tui.downloads import DownloadSession, format_speed
from retrofetch.tui.messages import (
    DownloadComplete,
    DownloadCrashed,
    DownloadUpdate,
    GameDone,
    GameSkipped,
    GameUnverified,
    QueueChanged,
    TorrentSetupRequired,
)
from retrofetch.tui.workers.download_worker import DownloadWorker, TorrentSetupGate


class RetrofetchApp(App[int]):
    CSS_PATH = "styles.tcss"
    TITLE = "Retrofetch"
    SUB_TITLE = "retro library manager"

    BINDINGS: ClassVar[list[BindingType]] = [
        Binding("q", "quit", "Quit"),
        Binding("ctrl+c", "quit", "Quit", show=False, priority=True),
        Binding("ctrl+k", "global_search", "Search all", show=True, priority=True),
        Binding("f6", "downloads", "Downloads", priority=True),
        ("question_mark", "help", "Help"),
    ]

    def __init__(
        self,
        *,
        config: Config,
        config_path: Path,
        consoles_yml: dict[str, Any],
        overrides: dict[str, ConsoleOverride],
        overrides_path: Path | None = None,
        first_run: bool = False,
    ) -> None:
        super().__init__()
        self.config = config
        self.config_path = config_path
        self.overrides_path = overrides_path or config_path.with_name("overrides.yml")
        self.consoles_yml = consoles_yml
        self.overrides = overrides
        self._first_run = first_run
        self.download_session: DownloadSession | None = None
        self._download_worker: DownloadWorker | None = None
        self._stop_event: threading.Event | None = None
        self._worker_done_event: _asyncio.Event | None = None
        self._header_timer: Timer | None = None
        self._setup_request: TorrentSetupGate | None = None
        self._catalog_sub_title: str = "retro library manager"
        self._quit_pending = False

    def on_mount(self) -> None:
        self._header_timer = self.set_interval(
            0.25, self._refresh_download_header, pause=True
        )
        if self._first_run:
            from retrofetch.tui.screens.setup import SetupScreen

            def _on_setup_done(result: bool | None) -> None:
                if not result:
                    self.exit(2)
                    return
                try:
                    self.config = load_config(self.config_path)
                except ConfigError:
                    self.exit(2)
                    return
                from retrofetch.logging_setup import setup_logging

                setup_logging(self.config.log_file)
                try:
                    self.overrides = load_overrides(self.overrides_path)
                except ConfigError:
                    self.overrides = {}
                self._open_fresh_home()

            self.push_screen(
                SetupScreen(config_path=self.config_path, defaults=self.config),
                _on_setup_done,
            )
        else:
            self._open_fresh_home()

    def _open_fresh_home(self) -> None:
        self.overrides = {
            shortname: override.model_copy(update={"include": [], "exclude": []})
            for shortname, override in self.overrides.items()
        }
        from retrofetch.tui.screens.home import HomeScreen

        self.push_screen(HomeScreen())

    def action_help(self) -> None:
        from retrofetch.tui.screens.help import HelpScreen

        self.push_screen(HelpScreen())

    def action_global_search(self) -> None:
        from retrofetch.tui.screens.global_search import GlobalSearchScreen

        if isinstance(self.screen, GlobalSearchScreen):
            return
        self.push_screen(GlobalSearchScreen())

    def start_download(
        self,
        console_entry: dict[str, Any],
        wantlist: list[str],
        *,
        dry_run: bool = False,
    ) -> bool:
        if (
            self._download_worker is not None
            and not self._download_worker.finished.is_set()
        ):
            self.show_toast(
                "A download batch is already running. F6 opens its progress.", "warning"
            )
            return False
        if self.download_session is not None and self.download_session.running:
            self.show_toast(
                "Finishing the previous batch; try again shortly.", "warning"
            )
            return False
        if not wantlist:
            self.show_toast("Choose games before starting a download.")
            return False
        session = DownloadSession(dict(console_entry), list(wantlist), dry_run)
        done_event = _asyncio.Event()

        def _signal_done() -> None:
            try:
                self.call_from_thread(done_event.set)
            except RuntimeError:
                pass

        worker = DownloadWorker(
            lambda message: self.post_message(DownloadUpdate(session, message)),
            on_finished=_signal_done,
        )
        self._stop_event = worker.start(
            console_entry=session.console_entry,
            wantlist=session.wantlist,
            config=self.config.model_copy(update={"dry_run": dry_run}),
            allow_torrent=True,
            consoles_yml=self.consoles_yml,
            dry_run=dry_run,
        )
        self.download_session = session
        self._download_worker = worker
        self._worker_done_event = done_event
        self.run_worker(worker.run, thread=True, group="download", exit_on_error=False)
        if self._header_timer is not None:
            self._header_timer.resume()
        self._refresh_download_header()
        return True

    def toggle_pause_download(self) -> bool | None:
        worker = self._download_worker
        session = self.download_session
        if (
            worker is None
            or worker.finished.is_set()
            or session is None
            or not session.running
            or session.cancelling
        ):
            return None
        paused = worker.toggle_pause()
        session.paused = paused
        session.revision += 1
        self._refresh_download_header()
        return paused

    def action_downloads(self) -> None:
        from retrofetch.tui.screens.download_progress import DownloadProgressScreen

        if self.download_session is None:
            self.show_toast(
                "No downloads yet. Choose games and review your queue first."
            )
            return
        if any(
            isinstance(screen, DownloadProgressScreen) for screen in self.screen_stack
        ):
            if not isinstance(self.screen, DownloadProgressScreen):
                self.show_toast(
                    "Downloads are open underneath this screen; Esc returns there."
                )
            else:
                self.download_session.unread = False
                self._refresh_download_header()
            return
        self.download_session.unread = False
        self.push_screen(DownloadProgressScreen())
        self._refresh_download_header()

    @staticmethod
    def _dedupe_titles(titles: Iterable[str]) -> list[str]:
        result: list[str] = []
        seen: set[str] = set()
        for title in titles:
            if title not in seen:
                seen.add(title)
                result.append(title)
        return result

    def persist_overrides(self) -> None:
        """Atomically persist current overrides to overrides.yml."""
        raw: Any = None
        if self.overrides_path.exists():
            try:
                raw = load_yaml_rt(self.overrides_path)
            except (ConfigError, OSError, YAMLError):
                raw = None
        if not isinstance(raw, dict):
            raw = CommentedMap()
        for shortname, override in self.overrides.items():
            raw[shortname] = override.model_dump(exclude_defaults=True)
        save_overrides(self.overrides_path, raw)

    def update_selection(
        self,
        shortname: str,
        include: Iterable[str],
        exclude: Iterable[str],
        *,
        persist: bool = False,
    ) -> ConsoleOverride:
        current = self.overrides.get(shortname, ConsoleOverride())
        clean_include = self._dedupe_titles(include)
        include_set = set(clean_include)
        clean_exclude = [
            title for title in self._dedupe_titles(exclude) if title not in include_set
        ]
        updated = current.model_copy(
            update={"include": clean_include, "exclude": clean_exclude}
        )
        self.overrides[shortname] = updated
        if persist:
            self.persist_overrides()
        for screen in self.screen_stack:
            screen.post_message(QueueChanged(shortname))
        return updated

    def queue_titles(
        self, shortname: str, titles: Iterable[str], *, persist: bool = False
    ) -> int:
        current = self.overrides.get(shortname, ConsoleOverride())
        include = list(current.include)
        existing = set(include)
        added = 0
        to_add: set[str] = set()
        for title in titles:
            if title not in existing:
                include.append(title)
                existing.add(title)
                added += 1
            to_add.add(title)
        exclude = [title for title in current.exclude if title not in to_add]
        if added == 0 and len(exclude) == len(current.exclude):
            return 0
        self.update_selection(shortname, include, exclude, persist=persist)
        return added

    def unqueue_titles(
        self, shortname: str, titles: Iterable[str], *, persist: bool = False
    ) -> int:
        current = self.overrides.get(shortname)
        if current is None or not current.include:
            return 0
        to_remove = set(titles)
        remaining = [title for title in current.include if title not in to_remove]
        removed = len(current.include) - len(remaining)
        if removed == 0:
            return 0
        self.update_selection(shortname, remaining, current.exclude, persist=persist)
        return removed

    def toggle_queue_title(
        self, shortname: str, title: str, *, persist: bool = False
    ) -> bool:
        current = self.overrides.get(shortname, ConsoleOverride())
        if title in current.include:
            self.unqueue_titles(shortname, [title], persist=persist)
            return False
        self.queue_titles(shortname, [title], persist=persist)
        return True

    def clear_queue(self, shortname: str, *, persist: bool = False) -> int:
        current = self.overrides.get(shortname)
        if current is None or not current.include:
            return 0
        cleared = len(current.include)
        self.update_selection(shortname, [], current.exclude, persist=persist)
        return cleared

    def queue_failed_titles(
        self, shortname: str, titles: Iterable[str], *, persist: bool = False
    ) -> int:
        return self.queue_titles(shortname, titles, persist=persist)

    def set_catalog_sub_title(self, text: str) -> None:
        self._catalog_sub_title = text
        self._refresh_download_header()

    def _refresh_download_header(self) -> None:
        session = self.download_session
        self.set_class(bool(session and session.running), "download-running")
        self.set_class(
            bool(
                session
                and session.unread
                and not session.running
                and (session.failed or session.error)
            ),
            "download-attention",
        )
        if session is not None and session.running:
            speed = format_speed(session.total_speed_bps)
            phase = (
                "Stopping"
                if session.cancelling
                else "Paused"
                if session.paused
                else "Downloads"
            )
            self.sub_title = f"F6 {phase} | {session.shortname} {session.processed_count}/{len(session.wantlist)} | {speed}"
        elif session is not None and session.unread:
            self.sub_title = f"F6 Downloads | {session.shortname}: {session.summary}"
        else:
            self.sub_title = self._catalog_sub_title

    def on_download_update(self, update: DownloadUpdate) -> None:
        update.stop()
        session, message = update.session, update.message
        if session is not self.download_session or not session.running:
            if isinstance(message, TorrentSetupRequired):
                message.request.resolve(False)
            return
        if isinstance(message, TorrentSetupRequired):
            self._request_torrent_setup(message)
            return
        previous = session.history_revision
        session.apply(message)
        if (
            session.history_revision != previous
            and not session.dry_run
            and (
                (
                    isinstance(message, (GameDone, GameUnverified))
                    and message.source != "dry-run"
                )
                or (isinstance(message, GameSkipped) and bool(message.filename))
            )
        ):
            self.unqueue_titles(session.shortname, [message.game])
        if isinstance(message, (DownloadComplete, DownloadCrashed)):
            from retrofetch.tui.screens.download_progress import DownloadProgressScreen

            if isinstance(self.screen, DownloadProgressScreen):
                session.unread = False
            if self._header_timer is not None:
                self._header_timer.pause()
            self._decline_setup()
            self._refresh_download_header()
            self.show_toast(
                f"{session.shortname}: {session.summary} F6 opens downloads.",
                "error" if session.error or session.failed else "information",
            )

    def _request_torrent_setup(self, message: TorrentSetupRequired) -> None:
        from retrofetch.tui.screens.torrent_setup import TorrentSetupScreen

        if (
            self._setup_request is not None
            or self._stop_event is None
            or self._stop_event.is_set()
        ):
            message.request.resolve(False)
            return
        request = message.request
        self._setup_request = request

        def resolved(result: bool | None) -> None:
            if self._setup_request is request:
                self._setup_request = None
                request.resolve(
                    result is True
                    and self._stop_event is not None
                    and not self._stop_event.is_set()
                )

        self.push_screen(
            TorrentSetupScreen(qbittorrent_path=self.config.qbittorrent_path), resolved
        )

    def _decline_setup(self) -> None:
        if self._setup_request is not None:
            self._setup_request.resolve(False)
            self._setup_request = None

    def cancel_download(self) -> None:
        if self._download_worker is None or self._download_worker.finished.is_set():
            return
        self._download_worker.pause_event.clear()
        if self._stop_event is not None:
            self._stop_event.set()
        self._decline_setup()
        if self.download_session is not None:
            self.download_session.paused = False
            self.download_session.cancelling = True
            self.download_session.revision += 1
        self._refresh_download_header()

    async def action_quit(self) -> None:
        if self._quit_pending:
            return
        if any(
            worker.group == "torrent-install" and not worker.is_finished
            for worker in self.workers
        ):
            self.show_toast(
                "qBittorrent setup is still running; quit after it finishes.", "warning"
            )
            return
        if (
            self._download_worker is not None
            and not self._download_worker.finished.is_set()
        ):
            from retrofetch.tui.screens.cancel_confirm import CancelConfirmScreen

            self._quit_pending = True

            def confirmed(result: bool | None) -> None:
                if result is True:
                    self.run_worker(self._finish_quit(), group="quit")
                else:
                    self._quit_pending = False

            self.push_screen(
                CancelConfirmScreen("Stop downloads safely and quit? (y/n)"), confirmed
            )
            return
        self._stop_header_timer()
        self._decline_setup()
        self.exit(0)

    def _stop_header_timer(self) -> None:
        if self._header_timer is not None:
            self._header_timer.stop()
            self._header_timer = None

    async def _finish_quit(self) -> None:
        self.cancel_download()
        worker = self._download_worker
        if worker is None or worker.finished.is_set():
            self._stop_header_timer()
            self.exit(0)
            return
        done_event = self._worker_done_event
        if done_event is not None:
            try:
                await _asyncio.wait_for(done_event.wait(), timeout=8.0)
            except _asyncio.TimeoutError:
                pass
        if worker.finished.is_set():
            self._stop_header_timer()
            self.exit(0)
            return
        self._quit_pending = False
        self.show_toast(
            "Downloads are still stopping safely; quit again after cleanup.", "warning"
        )

    def on_unmount(self) -> None:
        self._stop_header_timer()
        self.cancel_download()
        self._decline_setup()

    def show_toast(self, message: str, severity: str = "info") -> None:
        level = (
            "error"
            if severity == "error"
            else "warning"
            if severity == "warning"
            else "information"
        )
        self.notify(message, severity=level, timeout=5, markup=False)
