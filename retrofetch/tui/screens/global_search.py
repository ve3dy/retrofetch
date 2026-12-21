"""Global quick-search modal across all cached console catalogs (Ctrl+K)."""

from __future__ import annotations

from pathlib import Path
from typing import Any, ClassVar, cast

from textual import (
    work,  # pyright: ignore[reportMissingImports, reportAttributeAccessIssue]
)
from textual.app import ComposeResult  # pyright: ignore[reportMissingImports]
from textual.binding import Binding  # pyright: ignore[reportMissingImports]
from textual.containers import Vertical  # pyright: ignore[reportMissingImports]
from textual.coordinate import Coordinate  # pyright: ignore[reportMissingImports]
from textual.screen import ModalScreen  # pyright: ignore[reportMissingImports]
from textual.widgets import (  # pyright: ignore[reportMissingImports]
    DataTable,
    Input,
    Label,
)
from textual.worker import get_current_worker

from retrofetch.tui.downloads import cell_text
from retrofetch.tui.status_presentation import queue_checkbox
from retrofetch.wantlist_cache import load_cached

_MAX_RESULTS = 200


class GlobalSearchScreen(ModalScreen[None]):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("escape", "close", "Close", show=True, priority=True),
        Binding("space", "toggle_queue", "Queue", show=True),
        Binding("enter", "open_or_focus", "Open console", show=True, priority=True),
    ]

    def __init__(self) -> None:
        super().__init__()
        self._entries_by_shortname: dict[str, dict[str, Any]] = {}
        self._all_titles: list[tuple[str, str, str]] = []  # (shortname, title, folded)
        self._matches: list[tuple[str, str]] = []
        self._loaded = False
        self._console_count = 0
        self._filter_timer = None
        self._query = ""

    def compose(self) -> ComposeResult:
        with Vertical(id="global-search-panel"):
            yield Label("Global Search (Ctrl+K)", id="global-search-title")
            yield Input(
                placeholder="Type to search across all cached consoles...",
                id="global-search-input",
            )
            yield Label("Loading cached catalogs...", id="global-search-status", markup=False)
            yield DataTable(id="global-search-table", cursor_type="row")
            yield Label(
                "Enter: jump to console  |  Space: toggle queue  |  Esc: close",
                id="global-search-footer",
                markup=False,
            )

    def on_mount(self) -> None:
        table = self.query_one("#global-search-table", DataTable)
        table.add_column("Queue", width=5)
        table.add_column("Console", width=12)
        table.add_column("Title", width=58)
        self.query_one("#global-search-input", Input).focus()
        consoles = list(cast(Any, self.app).consoles_yml.get("consoles", []) or [])
        cache_dir = Path(cast(Any, self.app).config.cache_dir)
        self._load_all_cached(consoles, cache_dir)

    def on_unmount(self) -> None:
        if self._filter_timer is not None:
            self._filter_timer.stop()
            self._filter_timer = None

    @work(thread=True, exclusive=True, group="global-search-load")
    def _load_all_cached(
        self, consoles: list[dict[str, Any]], cache_dir: Path
    ) -> None:
        worker = get_current_worker()
        entries_map: dict[str, dict[str, Any]] = {}
        titles: list[tuple[str, str, str]] = []
        console_count = 0
        for entry in consoles:
            if worker.is_cancelled:
                return
            shortname = str(entry.get("shortname", ""))
            if not shortname:
                continue
            entries_map[shortname] = entry
            cached = load_cached(cache_dir, shortname)
            if cached is None or not cached.titles:
                continue
            console_count += 1
            folded_short = shortname.casefold()
            for title in cached.titles:
                titles.append((shortname, title, f"{title.casefold()} {folded_short}"))
        if not worker.is_cancelled:
            self.app.call_from_thread(
                self._on_index_loaded, entries_map, titles, console_count
            )

    def _on_index_loaded(
        self,
        entries_map: dict[str, dict[str, Any]],
        titles: list[tuple[str, str, str]],
        console_count: int,
    ) -> None:
        if not self.is_mounted:
            return
        self._entries_by_shortname = entries_map
        self._all_titles = titles
        self._loaded = True
        self._console_count = console_count
        self._render_matches()

    def _is_queued(self, shortname: str, title: str) -> bool:
        override = cast(Any, self.app).overrides.get(shortname)
        return bool(override and title in override.include)

    def _render_matches(self) -> None:
        query = self._query.casefold().strip()
        matches: list[tuple[str, str]] = []
        total_found = 0
        if query:
            terms = query.split()
            for shortname, title, folded in self._all_titles:
                if all(term in folded for term in terms):
                    total_found += 1
                    if len(matches) < _MAX_RESULTS:
                        matches.append((shortname, title))
        else:
            total_found = len(self._all_titles)
            matches = [
                (shortname, title)
                for shortname, title, _ in self._all_titles[:_MAX_RESULTS]
            ]
        self._matches = matches
        table = self.query_one("#global-search-table", DataTable)
        prev_row = table.cursor_row
        table.clear()
        for shortname, title in matches:
            queued = self._is_queued(shortname, title)
            table.add_row(
                queue_checkbox(queued),
                cell_text(shortname, 12, style="bold"),
                cell_text(title, 58),
            )
        if table.row_count:
            table.move_cursor(row=min(prev_row, table.row_count - 1))
        status = self.query_one("#global-search-status", Label)
        if not self._all_titles:
            status.update(
                "No cached catalogs yet. Highlight consoles on Home to cache them first."
            )
        elif query:
            shown = (
                f"showing first {len(matches)} of {total_found}"
                if total_found > len(matches)
                else f"{total_found} match(es)"
            )
            status.update(f"{shown} across {self._console_count} cached console(s).")
        else:
            status.update(
                f"{len(self._all_titles)} cached titles across {self._console_count} console(s). Type to filter."
            )

    def on_input_changed(self, event: Input.Changed) -> None:
        if event.input.id != "global-search-input":
            return
        self._query = event.value
        if not self._loaded:
            return
        if self._filter_timer is not None:
            self._filter_timer.stop()
        self._filter_timer = self.set_timer(0.10, self._render_matches)

    def check_action(self, action: str, parameters: tuple[object, ...]) -> bool | None:
        return not (
            isinstance(self.focused, Input) and action == "toggle_queue"
        )

    def _current_match(self) -> tuple[str, str] | None:
        table = self.query_one("#global-search-table", DataTable)
        row = table.cursor_row
        if 0 <= row < len(self._matches):
            return self._matches[row]
        return None

    def action_toggle_queue(self) -> None:
        table = self.query_one("#global-search-table", DataTable)
        row = table.cursor_row
        if not (0 <= row < len(self._matches)):
            return
        shortname, title = self._matches[row]
        app = cast(Any, self.app)
        toggle_fn = getattr(app, "toggle_queued_title", None)
        if toggle_fn is not None:
            queued = bool(toggle_fn(shortname, title))
        else:
            override = app.overrides.get(shortname)
            include = list(override.include) if override is not None else []
            exclude = list(override.exclude) if override is not None else []
            if title in include:
                include = [item for item in include if item != title]
                queued = False
            else:
                include.append(title)
                exclude = [item for item in exclude if item != title]
                queued = True
            app.update_selection(shortname, include, exclude)
        table.update_cell_at(Coordinate(row, 0), queue_checkbox(queued))

    def action_open_or_focus(self) -> None:
        if isinstance(self.focused, Input):
            if self._filter_timer is not None:
                self._filter_timer.stop()
                self._filter_timer = None
                if self._loaded:
                    self._render_matches()
            if self._matches:
                self.query_one("#global-search-table", DataTable).focus()
            return
        match = self._current_match()
        if match is None:
            return
        shortname, _title = match
        entry = self._entries_by_shortname.get(shortname)
        if entry is None:
            return
        app = cast(Any, self.app)
        from retrofetch.tui.screens.wantlist import WantlistScreen

        self.dismiss(None)
        app.push_screen(
            WantlistScreen(
                console_entry=entry,
                override=app.overrides.get(shortname),
            )
        )

    def action_close(self) -> None:
        self.dismiss(None)
