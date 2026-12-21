"""A reopenable view of the app-owned download session."""

from __future__ import annotations

from collections import deque
from typing import Any, ClassVar, cast

from textual.app import ComposeResult  # pyright: ignore[reportMissingImports]
from textual.binding import Binding  # pyright: ignore[reportMissingImports]
from textual.containers import (  # pyright: ignore[reportMissingImports]
    ScrollableContainer,
    Vertical,
)
from textual.screen import Screen  # pyright: ignore[reportMissingImports]
from textual.timer import Timer  # pyright: ignore[reportMissingImports]
from textual.widgets import (  # pyright: ignore[reportMissingImports]
    Collapsible,
    Footer,
    Header,
    Label,
    ProgressBar,
    Static,
)

from retrofetch.tui.downloads import (
    DownloadRecord,
    DownloadSession,
    format_bytes,
    format_eta,
    format_progress_bar,
    format_speed,
)
from retrofetch.tui.screens.cancel_confirm import CancelConfirmScreen
from retrofetch.tui.screens.state import StateScreen
from retrofetch.tui.status_presentation import present_download_record


class DownloadProgressScreen(Screen[None]):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("escape", "back", "Back", show=True),
        Binding("p", "toggle_pause", "Pause/Resume", show=True),
        Binding("r", "retry_failed", "Retry failed", show=True),
        Binding("c", "request_cancel", "Cancel", show=True),
        Binding("v", "details", "Details", show=True),
        Binding("h", "history", "History", show=True),
    ]

    def __init__(self) -> None:
        super().__init__()
        self._timer: Timer | None = None
        self._rows: dict[str, Vertical] = {}
        self._row_rendered: dict[str, tuple[str, str]] = {}
        self._recent_labels: deque[tuple[int, Label]] = deque()
        self._rendered_session_id: int | None = None
        self._rendered: tuple[Any, ...] | None = None
        self._history_rendered: tuple[Any, ...] | None = None
        self._binding_state: tuple[bool, bool, bool, bool] | None = None
        self._refreshing = False
        self._pending_refresh = False

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with ScrollableContainer(id="main-panel"):
            yield Label("Downloads", id="dl-title", markup=False)
            yield Label("", id="progress-context", markup=False)
            with Vertical(id="progress-overall"):
                yield Label("", id="progress-overall-text", markup=False)
                yield ProgressBar(total=1, show_eta=False, id="progress-overall-bar")
            yield Label("", id="summary-line", markup=False)
            yield Static("Active", classes="dl-section-title")
            yield Label("", id="progress-empty", markup=False)
            yield Vertical(id="progress-active")
            yield Static("Recent results", classes="dl-section-title")
            yield Vertical(id="progress-completed")
            with Collapsible(
                title="Verification and provider details",
                collapsed=True,
                id="progress-details",
            ):
                yield Label("", id="progress-detail-text", markup=False)
        yield Footer()

    async def on_mount(self) -> None:
        self._rendered = None
        self._history_rendered = None
        self._binding_state = None
        self._timer = self.set_interval(0.25, self._refresh_session)
        await self._refresh_session()

    async def on_screen_resume(self) -> None:
        session: DownloadSession | None = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
        if self._timer is not None and session is not None and session.running:
            self._timer.resume()
        await self._refresh_session()

    def on_unmount(self) -> None:
        if self._timer is not None:
            self._timer.stop()
            self._timer = None
        self._rows.clear()
        self._row_rendered.clear()
        self._recent_labels.clear()

    def _sync_timer(self, session: DownloadSession | None) -> None:
        if self._timer is None:
            return
        if session is not None and session.running:
            self._timer.resume()
        else:
            self._timer.pause()

    @staticmethod
    def _format_record_label(record: DownloadRecord) -> Label:
        text, status = present_download_record(
            record.outcome,
            record.title,
            detail=record.detail,
            verification=record.verification,
        )
        return Label(text, classes=f"dl-status-row status-{status}", markup=False)

    def _rebuild_details(self, session: DownloadSession) -> None:
        if not self.is_mounted:
            return
        details = [session.verification_detail] if session.verification_detail else []
        details.extend(session.notices)
        details.extend(
            f"{item.title}: {item.detail}"
            for item in session.active.values()
            if item.detail
        )
        for record in reversed(session.recent):
            metadata = "; ".join(
                value
                for value in (record.source, record.verification, record.detail)
                if value
            )
            if metadata:
                details.append(f"{record.title}: {metadata}")
        self.query_one("#progress-detail-text", Label).update(
            "\n".join(details) or "No additional details yet."
        )

    async def _refresh_session(self) -> None:
        if not self.is_mounted:
            return
        if self._refreshing:
            self._pending_refresh = True
            return
        self._refreshing = True
        try:
            await self._refresh_session_once()
        finally:
            self._refreshing = False
            if self._pending_refresh and self.is_mounted:
                self._pending_refresh = False
                self.call_after_refresh(self._refresh_session)

    async def _refresh_session_once(self) -> None:
        if not self.is_mounted:
            return
        session: DownloadSession | None = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
        if session is None:
            self._sync_timer(None)
            self.query_one("#progress-context", Label).update(
                "No download session. Go back and choose games to begin."
            )
            self.query_one("#progress-empty", Label).update("No downloads started.")
            self.query_one("#progress-overall", Vertical).display = False
            return
        if self.app.screen is self and not session.running:
            session.unread = False
        self._sync_timer(session)
        binding_state = (
            session.running,
            session.cancelling,
            session.paused,
            bool(session.failed_titles_by_console.get(session.shortname)),
        )
        if binding_state != self._binding_state:
            self._binding_state = binding_state
            self.app.refresh_bindings()
        snapshot = (
            id(session),
            session.revision,
            self.size.width,
            session.running,
            session.cancelling,
            session.paused,
        )
        if snapshot == self._rendered:
            return
        self._rendered = snapshot
        self.query_one("#progress-overall", Vertical).display = True
        mode = "Dry run" if session.dry_run else "Downloads"
        self.query_one("#dl-title", Label).update(f"{mode}: {session.shortname}")
        context = "Esc goes back. Downloads continue in this app; F6 reopens this view."
        if session.dry_run:
            context = "Preview only. No files are downloaded. Esc goes back; F6 reopens this view."
        elif not session.running:
            context = (
                "Session finished. Esc goes back; r retries failed; h opens download history."
                if session.failed_titles_by_console.get(session.shortname)
                else "Session finished. Esc goes back; h opens download history."
            )
        self.query_one("#progress-context", Label).update(context)
        overall_parts = [
            f"{session.processed_count} / {len(session.wantlist)} processed"
        ]
        if session.running:
            overall_parts.append(f"{session.remaining_count} remaining")
            if session.paused:
                overall_parts.append("Paused")
            elif session.active:
                overall_parts.append(format_speed(session.total_speed_bps))
                eta = session.overall_eta_seconds
                if eta is not None:
                    overall_parts.append(f"ETA {format_eta(eta)}")
        self.query_one("#progress-overall-text", Label).update(
            "  |  ".join(overall_parts)
        )
        self.query_one("#progress-overall-bar", ProgressBar).update(
            total=max(1, len(session.wantlist)), progress=session.fractional_progress
        )
        summary = self.query_one("#summary-line", Label)
        summary.update(f"Failed: {session.error}" if session.error else session.summary)
        summary.set_class(bool(session.error), "status-failed")
        empty = self.query_one("#progress-empty", Label)
        empty.display = not session.active
        empty.update(
            "Stopping downloads; waiting for cleanup."
            if session.cancelling and session.running
            else "Paused — press p to resume."
            if session.paused and session.running
            else "Preparing downloads; waiting for the next transfer."
            if session.running
            else "No active downloads. Session finished."
        )
        active = self.query_one("#progress-active", Vertical)
        for key in self._rows.keys() - session.active.keys():
            self._row_rendered.pop(key, None)
            await self._rows.pop(key).remove()
        for key, item in session.active.items():
            row = self._rows.get(key)
            if row is None:
                row = Vertical(
                    Label("", classes="dl-active-title", markup=False),
                    Label("", classes="dl-active-metrics", markup=False),
                    classes="dl-active-row",
                )
                await active.mount(row)
                self._rows[key] = row
            phase = item.stage.replace("_", " ").capitalize()
            if item.source:
                phase += f" via {item.source}"
            size = f"{format_bytes(item.downloaded)} / "
            bar = ""
            if item.total > 0:
                percent = min(100, max(0, item.downloaded * 100 / item.total))
                size += f"{format_bytes(item.total)} ({percent:.0f}%)"
                bar = format_progress_bar(item.downloaded, item.total)
            else:
                size += "size unknown"
            metrics = (
                f"{phase}  {bar}  {size}  {format_speed(item.speed_bps)}"
                if bar
                else f"{phase}  {size}  {format_speed(item.speed_bps)}"
            )
            if item.eta_seconds is not None:
                metrics += f"  ETA {format_eta(item.eta_seconds)}"
            if item.seeds is not None and item.peers is not None:
                peers = f"  {item.seeds} seeds / {item.peers} peers"
                if len(metrics + peers) <= max(0, self.size.width - 8):
                    metrics += peers
            rendered = (item.title, metrics)
            if self._row_rendered.get(key) != rendered:
                self._row_rendered[key] = rendered
                row.query_one(".dl-active-title", Label).update(item.title)
                row.query_one(".dl-active-metrics", Label).update(metrics)
        history_snapshot = (id(session), session.history_revision)
        if history_snapshot != self._history_rendered:
            self._history_rendered = history_snapshot
            recent = self.query_one("#progress-completed", Vertical)
            if self._rendered_session_id != id(session):
                await recent.remove_children()
                self._recent_labels.clear()
                self._rendered_session_id = id(session)
            seen_ids = {rid for rid, _ in self._recent_labels}
            for record in session.recent:
                rid = id(record)
                if rid in seen_ids:
                    continue
                label = self._format_record_label(record)
                if recent.children:
                    await recent.mount(label, before=0)
                else:
                    await recent.mount(label)
                self._recent_labels.appendleft((rid, label))
                seen_ids.add(rid)
            while len(self._recent_labels) > 50:
                _old_id, old_label = self._recent_labels.pop()
                await old_label.remove()
        details_widget = self.query_one("#progress-details", Collapsible)
        if not details_widget.collapsed:
            self._rebuild_details(session)

    def on_collapsible_expanded(self, event: Collapsible.Expanded) -> None:
        if event.collapsible.id == "progress-details":
            session: DownloadSession | None = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
            if session is not None:
                self._rebuild_details(session)

    def check_action(self, action: str, parameters: tuple[object, ...]) -> bool | None:
        session: DownloadSession | None = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
        if action == "request_cancel":
            return session is not None and session.running and not session.cancelling
        if action == "toggle_pause":
            return (
                session is not None
                and session.running
                and not session.cancelling
                and hasattr(self.app, "toggle_pause_download")
            )
        if action == "retry_failed":
            return (
                session is not None
                and not session.running
                and bool(session.failed_titles_by_console.get(session.shortname))
                and hasattr(self.app, "start_download")
            )
        return True

    def action_back(self) -> None:
        self.dismiss(None)

    def action_toggle_pause(self) -> None:
        toggle = getattr(self.app, "toggle_pause_download", None)
        if toggle is None:
            return
        paused = toggle()
        if paused is not None:
            self.app.refresh_bindings()
            self.call_after_refresh(self._refresh_session)

    def action_retry_failed(self) -> None:
        session: DownloadSession | None = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
        if session is None or session.running:
            return
        failed = list(session.failed_titles_by_console.get(session.shortname, []))
        if not failed:
            return
        app = cast(Any, self.app)
        if hasattr(app, "start_download") and app.start_download(
            session.console_entry, failed, dry_run=False
        ):
            self._rendered = None
            self._history_rendered = None
            if self._timer is not None:
                self._timer.resume()
            self.call_after_refresh(self._refresh_session)

    def action_request_cancel(self) -> None:
        session = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
        if session is not None and session.running and not session.cancelling:
            self.app.push_screen(CancelConfirmScreen(), self._on_cancel_decision)

    def _on_cancel_decision(self, confirmed: bool | None) -> None:
        if confirmed:
            self.app.cancel_download()  # pyright: ignore[reportAttributeAccessIssue]
            self.app.refresh_bindings()
            self.call_after_refresh(self._refresh_session)

    def action_details(self) -> None:
        details = self.query_one("#progress-details", Collapsible)
        details.collapsed = not details.collapsed
        if not details.collapsed:
            session: DownloadSession | None = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
            if session is not None:
                self._rebuild_details(session)

    def action_history(self) -> None:
        session = self.app.download_session  # pyright: ignore[reportAttributeAccessIssue]
        if session is not None:
            self.app.push_screen(StateScreen(console_entry=session.console_entry))
