"""Read-only, asynchronously loaded download history for a console."""

from __future__ import annotations

from pathlib import Path
from typing import Any, ClassVar

from rich.text import Text
from textual import work
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Vertical, VerticalScroll
from textual.screen import Screen
from textual.widgets import DataTable, Footer, Header, Input, Label
from textual.worker import get_current_worker

from retrofetch.state import GameEntry, State, load_state, state_path
from retrofetch.tui.downloads import cell_text, format_bytes
from retrofetch.tui.status_presentation import (
    present_persisted_status,
    present_verification_label,
)

_STATE_FILTERS: tuple[tuple[str, str], ...] = (
    ("all", "All"),
    ("verified", "Verified"),
    ("unverified", "Unverified"),
    ("failed", "Failed"),
    ("cancelled", "Cancelled"),
)


class StateScreen(Screen[None]):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("slash", "focus_filter", "Search", show=True, key_display="/"),
        Binding("f", "cycle_filter", "Filter", show=True),
        Binding("R", "queue_failed", "Queue failed", show=True),
        Binding("r", "refresh", "Refresh", show=True),
        Binding("escape", "back", "Back", show=True),
    ]

    def __init__(self, *, console_entry: dict[str, Any]) -> None:
        super().__init__()
        self.console_entry = console_entry
        self.shortname = str(console_entry.get("shortname", "?"))
        self._games: dict[str, GameEntry] = {}
        self._folded_titles: dict[str, str] = {}
        self._filter_query = ""
        self._filter_idx = 0
        self._base_summary = "Loading history…"
        self._generation = 0
        self._table_width = 0

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Vertical(id="main-panel"):
            yield Label(Text(f"History / {self.shortname}"), id="st-title")
            yield Label("Loading history…", id="st-summary")
            yield Input(placeholder="filter history... (/ to search)", id="state-filter")
            yield DataTable(id="state-table", cursor_type="row")
            with VerticalScroll(id="history-details-pane"):
                yield Label("", id="history-details")
        yield Footer()

    def on_mount(self) -> None:
        table = self.query_one("#state-table", DataTable)
        self._render_table()
        table.focus()

    def on_screen_resume(self) -> None:
        if (
            self.query("#state-table")
            and self.query_one("#state-table", DataTable).columns
        ):
            self.action_refresh()

    def action_refresh(self) -> None:
        self._generation += 1
        self.query_one("#st-summary", Label).update(
            "Refreshing history…" if self._games else "Loading history…"
        )
        root = self.app.config.roms_root  # pyright: ignore[reportAttributeAccessIssue]
        self._load_history(Path(root), self._generation)

    @work(thread=True, exclusive=True)
    def _load_history(self, root: Path, generation: int) -> None:
        worker = get_current_worker()
        try:
            path = state_path(self.shortname, root)
            existed = path.exists()
            state = load_state(self.shortname, root)
            recovered = existed and not path.exists()
        except (OSError, ValueError, TypeError, KeyError) as exc:
            if not worker.is_cancelled:
                self.app.call_from_thread(self._show_failure, generation, str(exc))
        else:
            if not worker.is_cancelled:
                self.app.call_from_thread(
                    self._show_history, generation, state, recovered
                )

    def _show_failure(self, generation: int, error: str) -> None:
        if not self.is_mounted or generation != self._generation:
            return
        retained = " Showing the previous snapshot." if self._games else ""
        self.query_one("#st-summary", Label).update(
            Text(
                f"Could not load history: {error}.{retained} Press r to retry or Esc to go back."
            )
        )
        if not self._games:
            self.query_one("#history-details", Label).update(
                "History is unavailable. Your downloads have not been changed."
            )

    @staticmethod
    def _result(game: GameEntry) -> str:
        return present_persisted_status(
            game.outcome or game.status, context="history"
        ).label

    @staticmethod
    def _result_style(game: GameEntry) -> str:
        return present_persisted_status(
            game.outcome or game.status, context="history"
        ).style

    def _matches_filter(self, key: str, game: GameEntry, query: str) -> bool:
        if query and query not in self._folded_titles.get(key, game.title.casefold()):
            return False
        filter_key = _STATE_FILTERS[self._filter_idx][0]
        if filter_key == "all":
            return True
        status = game.outcome or game.status
        if filter_key == "verified":
            return status == "acquired"
        return status == filter_key

    def _filtered_items(self) -> list[tuple[str, GameEntry]]:
        query = self._filter_query.casefold().strip()
        return [
            (key, game)
            for key, game in self._games.items()
            if self._matches_filter(key, game, query)
        ]

    def _update_summary_label(self) -> None:
        key, label = _STATE_FILTERS[self._filter_idx]
        suffix = f"  |  Filter: {label}" if key != "all" else ""
        self.query_one("#st-summary", Label).update(self._base_summary + suffix)

    def on_resize(self) -> None:
        if self.is_mounted:
            self.call_after_refresh(self._resize_table)

    def _resize_table(self) -> None:
        if (
            self.query_one("#state-table", DataTable).content_size.width
            != self._table_width
        ):
            self._render_table()

    def _render_table(self, selected: str | None = None) -> None:
        table = self.query_one("#state-table", DataTable)
        if selected is None and table.row_count:
            selected = table.coordinate_to_cell_key(
                table.cursor_coordinate
            ).row_key.value
        table.clear(columns=True)
        self._table_width = table.content_size.width
        # Reserve four cells of padding plus the vertical scrollbar.
        title_width = max(5, self._table_width - table.scrollbar_size_vertical - 42)
        for label, width in (
            ("Game", title_width),
            ("Result", 11),
            ("Size", 8),
            ("Provider", 15),
        ):
            table.add_column(label, width=width)
        visible = self._filtered_items()
        selected_row = 0
        for index, (key, game) in enumerate(visible):
            size = (
                game.size_bytes if game.size_bytes is not None else game.selected_bytes
            )
            table.add_row(
                cell_text(game.title, title_width),
                Text(self._result(game), style=self._result_style(game)),
                cell_text(format_bytes(size) if size is not None else "—", 8),
                cell_text(game.provider or game.source or "—", 15),
                key=key,
            )
            if key == selected:
                selected_row = index
        if visible:
            table.move_cursor(row=selected_row)
            self._show_details(visible[selected_row][0])
        else:
            self.query_one("#history-details", Label).update("")

    def _show_history(
        self, generation: int, state: State, recovered: bool = False
    ) -> None:
        if not self.is_mounted or generation != self._generation:
            return
        table = self.query_one("#state-table", DataTable)
        selected = (
            table.coordinate_to_cell_key(table.cursor_coordinate).row_key.value
            if table.row_count
            else None
        )
        selected_game = self._games.get(selected or "")
        self._games.clear()
        self._folded_titles.clear()
        downloaded = attention = pending = skipped = 0
        for index, game in enumerate(state.games):
            key = f"{index}:{game.item_id or ''}"
            self._games[key] = game
            self._folded_titles[key] = game.title.casefold()
            if (
                selected_game is not None
                and game.item_id
                and game.item_id == selected_game.item_id
            ):
                selected = key
            result = self._result(game)
            downloaded += result == "Downloaded"
            attention += result in ("Failed", "Cancelled")
            pending += result == "In progress"
            skipped += result == "Skipped"
        summary = f"Downloaded {downloaded}  /  Needs attention {attention}  /  In progress {pending}"
        if skipped:
            summary += f"  /  Skipped {skipped}"
        self._base_summary = (
            "Unreadable history was preserved in a .corrupt backup beside the state file. Press r to refresh or Esc to go back."
            if recovered
            else summary
            if state.games
            else "No download history for this console yet. Go back to browse games."
        )
        self._update_summary_label()
        self._render_table(selected)

    def on_data_table_row_highlighted(self, event: DataTable.RowHighlighted) -> None:
        self._show_details(event.row_key.value)

    def _show_details(self, key: str | None) -> None:
        game = self._games.get(key or "")
        if game is None:
            return
        verification = present_verification_label(game.verification)
        lines = [
            game.title,
            f"Result: {self._result(game)}  /  Verification: {verification}",
            f"Filename: {game.filename or game.final_path or 'Not recorded'}",
        ]
        lines.append(f"Provider: {game.provider or game.source or 'Not recorded'}")
        if game.item_id:
            lines.append(f"Item ID: {game.item_id}")
        if game.attempts:
            latest = game.attempts[-1]
            lines.append(
                f"Latest attempt ({latest.ts}, {latest.source}): {latest.result}"
            )
            failure = next(
                (
                    attempt
                    for attempt in reversed(game.attempts)
                    if "failed" in attempt.result
                    or attempt.result.startswith("unexpected:")
                ),
                None,
            )
            if failure is not None and failure is not latest:
                lines.append(
                    f"Last failure ({failure.ts}, {failure.source}): {failure.result}"
                )
        if self._result(game) in ("Failed", "Cancelled"):
            lines.append(
                "Retry from the queue, or choose this game in the browser if the queue is empty."
            )
        self.query_one("#history-details", Label).update(Text("\n".join(lines)))

    def check_action(self, action: str, parameters: tuple[object, ...]) -> bool | None:
        return not (
            isinstance(self.focused, Input)
            and action not in {"back", "focus_filter"}
        )

    def on_input_changed(self, event: Input.Changed) -> None:
        if event.input.id == "state-filter":
            self._filter_query = event.value
            self._render_table()

    def on_input_submitted(self, event: Input.Submitted) -> None:
        if event.input.id == "state-filter":
            self.query_one("#state-table", DataTable).focus()

    def action_focus_filter(self) -> None:
        self.query_one("#state-filter", Input).focus()

    def action_cycle_filter(self) -> None:
        self._filter_idx = (self._filter_idx + 1) % len(_STATE_FILTERS)
        self._update_summary_label()
        self._render_table()

    def action_queue_failed(self) -> None:
        failed_titles: list[str] = []
        seen: set[str] = set()
        for game in self._games.values():
            if self._result(game) in ("Failed", "Cancelled") and game.title not in seen:
                seen.add(game.title)
                failed_titles.append(game.title)
        if not failed_titles:
            show_toast = getattr(self.app, "show_toast", None)
            if show_toast is not None:
                show_toast("No failed or cancelled games to queue.")
            return
        queue_titles = getattr(self.app, "queue_titles", None)
        if queue_titles is not None:
            added = int(queue_titles(self.shortname, failed_titles))
        else:
            update_selection = getattr(self.app, "update_selection", None)
            overrides = getattr(self.app, "overrides", None)
            if update_selection is None or overrides is None:
                return
            current = overrides.get(self.shortname)
            include = list(current.include) if current is not None else []
            exclude = list(current.exclude) if current is not None else []
            added = 0
            for title in failed_titles:
                if title not in include:
                    include.append(title)
                    added += 1
                if title in exclude:
                    exclude.remove(title)
            update_selection(self.shortname, include, exclude)
        show_toast = getattr(self.app, "show_toast", None)
        if show_toast is not None:
            show_toast(
                f"Queued {len(failed_titles)} failed/cancelled game(s) for {self.shortname} (+{added} new)."
            )

    def action_back(self) -> None:
        if isinstance(self.focused, Input):
            self.query_one("#state-table", DataTable).focus()
        else:
            self.dismiss(None)
