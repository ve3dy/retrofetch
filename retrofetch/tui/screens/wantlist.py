"""Browse a complete catalog and edit the shared session-only queue."""

from __future__ import annotations

# pyright: reportAttributeAccessIssue=false
import logging
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any, ClassVar

from rich.text import Text
from textual import (
    work,  # pyright: ignore[reportMissingImports, reportAttributeAccessIssue]
)
from textual.app import ComposeResult  # pyright: ignore[reportMissingImports]
from textual.binding import Binding  # pyright: ignore[reportMissingImports]
from textual.containers import Vertical  # pyright: ignore[reportMissingImports]
from textual.coordinate import Coordinate
from textual.css.query import NoMatches
from textual.events import DescendantBlur
from textual.screen import Screen  # pyright: ignore[reportMissingImports]
from textual.widgets import (  # pyright: ignore[reportMissingImports]
    DataTable,
    Footer,
    Header,
    Input,
    Label,
)
from textual.worker import get_current_worker

from retrofetch.catalog import parse_nointro_name
from retrofetch.config import ConsoleOverride
from retrofetch.state import load_state
from retrofetch.tui.downloads import cell_text
from retrofetch.tui.messages import QueueChanged, WantlistFailed, WantlistReady
from retrofetch.tui.status_presentation import present_wantlist_title, queue_checkbox
from retrofetch.wantlist_cache import get_or_fetch_wantlist, invalidate

logger = logging.getLogger(__name__)

_SPINNER_FRAMES = ("|", "/", "-", "\\")
_SPINNER_INTERVAL_S = 0.12

_STATUS_FILTERS: tuple[tuple[str, str], ...] = (
    ("all", "All"),
    ("not_downloaded", "Not downloaded"),
    ("queued", "Queued"),
    ("downloaded", "Downloaded"),
    ("attention", "Failed/Unverified"),
    ("excluded", "Excluded"),
)


@dataclass
class WantlistFilter:
    """Cohesive filter and sort state for WantlistScreen."""

    query: str = ""
    status_idx: int = 0
    region_idx: int = 0
    queued_only: bool = False
    sort_mode: str = "rank"

    @property
    def status_key(self) -> str:
        return _STATUS_FILTERS[self.status_idx][0]

    @property
    def status_label(self) -> str:
        return _STATUS_FILTERS[self.status_idx][1]

    def region_label(self, available_regions: list[str]) -> str:
        if 0 <= self.region_idx < len(available_regions):
            return available_regions[self.region_idx]
        return "All"

    def cycle_status(self) -> None:
        self.status_idx = (self.status_idx + 1) % len(_STATUS_FILTERS)
        if self.status_key != "queued":
            self.queued_only = False

    def cycle_region(self, available_regions: list[str]) -> bool:
        if len(available_regions) <= 1:
            return False
        self.region_idx = (self.region_idx + 1) % len(available_regions)
        return True

    def toggle_queued_only(self) -> None:
        self.queued_only = not self.queued_only

    def matches_status(
        self,
        title: str,
        *,
        include: set[str],
        exclude: set[str],
        persisted_status: dict[str, str],
    ) -> bool:
        if self.queued_only and title not in include:
            return False
        key = self.status_key
        if key == "all":
            return True
        downloaded = persisted_status.get(title) in (
            "acquired",
            "verified",
            "unverified",
        )
        if key == "not_downloaded":
            return not downloaded and title not in exclude
        if key == "queued":
            return title in include
        if key == "downloaded":
            return downloaded
        if key == "attention":
            return persisted_status.get(title) in ("failed", "unverified", "cancelled")
        if key == "excluded":
            return title in exclude
        return True

    def apply(
        self,
        folded_titles: list[tuple[str, str]],
        *,
        title_regions: dict[str, frozenset[str]],
        available_regions: list[str],
        include: set[str],
        exclude: set[str],
        persisted_status: dict[str, str],
    ) -> list[str]:
        query = self.query.casefold().strip()
        region = self.region_label(available_regions)
        check_region = region != "All"
        check_status = self.queued_only or self.status_key != "all"
        filtered = [
            title
            for title, folded in folded_titles
            if (not query or query in folded)
            and (not check_region or region in title_regions.get(title, ()))
            and (
                not check_status
                or self.matches_status(
                    title,
                    include=include,
                    exclude=exclude,
                    persisted_status=persisted_status,
                )
            )
        ]
        if self.sort_mode == "alpha":
            filtered.sort(key=str.casefold)
        return filtered


class WantlistScreen(Screen[None]):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("escape", "cancel", "Back", show=True, priority=True),
        Binding("space", "toggle_include", "Queue", show=True),
        Binding("enter", "enter", "Review queue", show=True, priority=True),
        Binding("d", "open_queue", "Review queue", show=False),
        Binding("slash", "focus_filter", "Search", show=True, key_display="/"),
        Binding("f", "cycle_status_filter", "Filter", show=True),
        Binding("R", "cycle_region_filter", "Region", show=True),
        Binding("t", "quick_select_top", "Top N", show=True),
        Binding("p", "toggle_page", "Page", show=True),
        Binding("s", "queued_only", "Queued only", show=True),
        Binding("x", "toggle_exclude", "Exclude", show=True),
        Binding("ctrl+a", "select_filtered", "Queue results", show=True),
        Binding("ctrl+u", "clear_filtered", "Clear results", show=True),
        Binding("r", "refresh", "Refresh", show=True),
        Binding("pageup", "page_prev", "Prev page", show=True),
        Binding("pagedown", "page_next", "Next page", show=True),
    ]

    _PAGE_SIZE = 100
    _FILTER_DEBOUNCE_S = 0.15

    def __init__(
        self,
        *,
        console_entry: dict[str, Any],
        override: ConsoleOverride | None,
    ) -> None:
        super().__init__()
        self.console_entry = console_entry
        self.shortname = str(console_entry.get("shortname", "?"))
        self.override = override or ConsoleOverride()
        # Refresh from the shared session selection before every mutation.
        self._include: set[str] = set(self.override.include)
        self._exclude: set[str] = set(self.override.exclude)
        self._wantlist: list[str] = []
        self._folded_titles: list[tuple[str, str]] = []
        self._filtered_wantlist: list[str] = []
        self._filter = WantlistFilter()
        self._filter_timer = None
        self._status_timer = None
        self._page = 0
        self._status = ""
        self._available_regions: list[str] = ["All"]
        self._title_regions: dict[str, frozenset[str]] = {}
        self._persisted_status: dict[str, str] = {}
        self._loaded = False
        self._loading = False
        self._dirty = False
        self._last_saved_selection: tuple[tuple[str, ...], tuple[str, ...]] | None = None
        self._spinner_timer = None
        self._spinner_index: int = 0
        self._session_status_key: tuple[int, int] | None = None
        self._rendered_status: dict[int, tuple[str, str]] = {}
        self._table_width = 0

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Vertical(id="main-panel"):
            yield Label(
                f"Browse games: {self.shortname}", id="browser-title", markup=False
            )
            yield Label(
                "Space queues a game. Selections stay for this session; Esc goes back.",
                id="browser-context",
            )
            yield Input(placeholder="search titles...", id="wantlist-filter")
            yield Label("", id="status-line")
            yield DataTable(id="wantlist-table")
            yield Label("", id="game-detail", markup=False)
        yield Footer()

    def on_mount(self) -> None:
        table: DataTable = self.query_one("#wantlist-table", DataTable)
        self._set_columns(table)
        table.cursor_type = "row"
        table.focus()
        self._sync_selection()
        self._load_persisted_state(Path(self.app.config.roms_root))
        self._begin_load()
        self._status_timer = self.set_interval(0.25, self._refresh_download_status)

    def on_unmount(self) -> None:
        self._stop_loading_spinner()
        if self._filter_timer is not None:
            self._filter_timer.stop()
            self._filter_timer = None
        if self._status_timer is not None:
            self._status_timer.stop()
            self._status_timer = None

    @work(thread=True, exclusive=True, group="wantlist-state")
    def _load_persisted_state(self, roms_root: Path) -> None:
        worker = get_current_worker()
        try:
            state = load_state(self.shortname, roms_root)
        except (OSError, ValueError, TypeError, KeyError):
            return
        mapping: dict[str, str] = {}
        for game in state.games:
            status = game.outcome or game.status
            if status:
                mapping[game.title] = status
        if not worker.is_cancelled:
            self.app.call_from_thread(self._apply_persisted_state, mapping)

    def _apply_persisted_state(self, mapping: dict[str, str]) -> None:
        if not self.is_mounted:
            return
        self._persisted_status = mapping
        if self._loaded:
            if self._status_filter_key() != "all":
                self._apply_title_filter(reset_page=False)
                self._render_page()
            else:
                self._update_visible_status_cells()

    def _update_visible_status_cells(self) -> None:
        table = self.query_one("#wantlist-table", DataTable)
        start = self._page * self._PAGE_SIZE
        page_titles = self._filtered_wantlist[start : start + self._PAGE_SIZE]
        if len(page_titles) != table.row_count:
            return
        for row, title in enumerate(page_titles):
            styled = self._title_status_styled(title)
            if self._rendered_status.get(row) != styled:
                self._rendered_status[row] = styled
                table.update_cell_at(
                    Coordinate(row, 2), cell_text(styled[0], 16, style=styled[1])
                )

    def _refresh_download_status(self) -> None:
        if not self.is_mounted or not self._loaded or not self.is_current:
            return
        session = self.app.download_session
        key = (id(session), session.status_revision if session is not None else 0)
        if key == self._session_status_key:
            return
        self._session_status_key = key
        self._update_visible_status_cells()

    @staticmethod
    def _cell_text(value: str, width: int, *, style: str = "") -> Text:
        return cell_text(value, width, style=style)

    def _set_columns(self, table: DataTable) -> int:
        self._table_width = table.content_size.width
        # Reserve all cell padding and the scrollbar before assigning title space.
        title_width = max(
            5, self._table_width - table.styles.scrollbar_size_vertical - 27
        )
        table.add_column("Queue", width=5)
        table.add_column("Title", width=title_width)
        table.add_column("Status", width=16)
        return title_width

    def on_resize(self) -> None:
        if self._loaded:
            self.call_after_refresh(self._resize_table)

    def _resize_table(self) -> None:
        if not self.is_mounted:
            return
        if (
            self.query_one("#wantlist-table", DataTable).content_size.width
            != self._table_width
        ):
            self._render_page()

    def on_data_table_row_highlighted(self) -> None:
        self._update_game_detail()

    def _update_game_detail(self) -> None:
        self.query_one("#game-detail", Label).update(Text(self._current_title() or ""))

    def _begin_load(self, *, invalidate_first: bool = False) -> None:
        if self._loading:
            return
        self._loading = True
        self._loaded = False
        self._start_loading_spinner()
        if invalidate_first:
            self._kick_load(invalidate_first=True)
        else:
            self._kick_load()

    def _start_loading_spinner(self) -> None:
        self._spinner_index = 0
        self._update_loading_status_line()
        if self._spinner_timer is None:
            try:
                self._spinner_timer = self.set_interval(
                    _SPINNER_INTERVAL_S, self._tick_spinner
                )
            except RuntimeError:
                self._spinner_timer = None

    def _stop_loading_spinner(self) -> None:
        if self._spinner_timer is not None:
            self._spinner_timer.stop()
            self._spinner_timer = None

    def _tick_spinner(self) -> None:
        # Stop ticking once the load finishes (either way, the status line
        # gets overwritten by _refresh_status_line on WantlistReady or
        # _set_status on WantlistFailed).
        if self._loaded:
            self._stop_loading_spinner()
            return
        self._spinner_index = (self._spinner_index + 1) % len(_SPINNER_FRAMES)
        self._update_loading_status_line()

    def _update_loading_status_line(self) -> None:
        frame = _SPINNER_FRAMES[self._spinner_index]
        self._set_status(f"Loading games for {self.shortname}...  {frame}")

    @work(thread=True, exclusive=True, group="wantlist-load")
    def _kick_load(self, invalidate_first: bool = False) -> None:
        if invalidate_first:
            try:
                invalidate(self.app.config.cache_dir, self.shortname)
            except (OSError, RuntimeError) as exc:
                logger.warning("Cache invalidation failed: %s", type(exc).__name__)
        try:
            titles, from_cache = get_or_fetch_wantlist(
                console_entry=self.console_entry,
                overrides=None,  # raw ranking; UI applies user's include/exclude
                config=self.app.config,  # pyright: ignore[reportAttributeAccessIssue]
                limit=0,
            )
        except Exception as exc:
            # Isolate catalog adapters; raw tracebacks may contain credentials.
            logger.exception("Catalog load failed: %s", type(exc).__name__, exc_info=False)
            self.post_message(WantlistFailed(self.shortname, str(exc)))
            return
        self.post_message(WantlistReady(self.shortname, titles, from_cache))

    def _index_regions(self) -> None:
        counts: Counter[str] = Counter()
        mapping: dict[str, frozenset[str]] = {}
        for title in self._wantlist:
            parsed = parse_nointro_name(title)
            if parsed.regions:
                reg_set = frozenset(parsed.regions)
                mapping[title] = reg_set
                counts.update(reg_set)
        ordered = [region for region, _ in counts.most_common()]
        self._title_regions = mapping
        self._available_regions = ["All", *ordered]
        self._filter.region_idx = 0

    def on_wantlist_ready(self, message: WantlistReady) -> None:
        if message.console != self.shortname or not self.is_mounted:
            return
        self._loading = False
        self._wantlist = list(message.titles)
        self._folded_titles = [(title, title.casefold()) for title in self._wantlist]
        self._index_regions()
        self._apply_title_filter(reset_page=True)
        self._loaded = True
        self._status = ""
        self._page = 0
        self._stop_loading_spinner()
        self._render_page()

    def on_wantlist_failed(self, message: WantlistFailed) -> None:
        if message.console != self.shortname or not self.is_mounted:
            return
        self._loading = False
        self._wantlist = []
        self._folded_titles = []
        self._filtered_wantlist = []
        self._title_regions = {}
        self._available_regions = ["All"]
        self._filter.region_idx = 0
        self._loaded = True
        self._stop_loading_spinner()
        self._set_status(f"error: {message.reason}")
        self._render_page()

    def _status_filter_key(self) -> str:
        return self._filter.status_key

    def _status_filter_label(self) -> str:
        return self._filter.status_label

    def _region_filter_label(self) -> str:
        return self._filter.region_label(self._available_regions)

    def _render_page(self) -> None:
        table = self.query_one("#wantlist-table", DataTable)
        row = table.cursor_row
        self._sync_selection()
        table.clear(columns=True)
        title_width = self._set_columns(table)
        self._rendered_status.clear()
        start = self._page * self._PAGE_SIZE
        for idx, title in enumerate(
            self._filtered_wantlist[start : start + self._PAGE_SIZE]
        ):
            styled = self._title_status_styled(title)
            self._rendered_status[idx] = styled
            table.add_row(
                queue_checkbox(title in self._include),
                cell_text(title, title_width),
                cell_text(styled[0], 16, style=styled[1]),
            )
        if table.row_count:
            table.move_cursor(row=min(row, table.row_count - 1))
        self._refresh_status_line()
        self._update_game_detail()

    def _title_status_styled(self, title: str) -> tuple[str, str]:
        session = self.app.download_session
        activity = (
            session.title_status.get(title, "")
            if session is not None and session.shortname == self.shortname
            else ""
        )
        badge = present_wantlist_title(
            live_activity=activity,
            persisted_status=self._persisted_status.get(title, ""),
            excluded=title in self._exclude,
            queued=title in self._include,
        )
        return badge.label, badge.style

    def _title_status(self, title: str) -> str:
        return self._title_status_styled(title)[0]

    def _is_downloaded(self, title: str) -> bool:
        return self._persisted_status.get(title) in ("acquired", "verified", "unverified")

    def _sync_selection(self) -> None:
        self.override = self.app.overrides.get(self.shortname) or ConsoleOverride()
        self._include = set(self.override.include)
        self._exclude = set(self.override.exclude)

    def _save_selection(self) -> None:
        ordered_include = sorted(self._include)
        ordered_exclude = sorted(self._exclude)
        self._last_saved_selection = (tuple(ordered_include), tuple(ordered_exclude))
        self.app.update_selection(self.shortname, ordered_include, ordered_exclude)
        if self._filter.queued_only or self._status_filter_key() in ("queued", "excluded"):
            self._apply_title_filter(reset_page=False)
        self._render_page()

    def on_queue_changed(self, message: QueueChanged) -> None:
        if message.console != self.shortname or not self._loaded or not self.is_mounted:
            return
        override = self.app.overrides.get(self.shortname) or ConsoleOverride()
        current_key = (tuple(override.include), tuple(override.exclude))
        if current_key == self._last_saved_selection:
            self._last_saved_selection = None
            return
        if not self.is_current:
            self._dirty = True
            return
        self._sync_selection()
        self._apply_title_filter(reset_page=False)
        self._render_page()

    def on_screen_resume(self) -> None:
        if not self._loaded:
            return
        if self._dirty:
            self._dirty = False
            self._sync_selection()
            self._apply_title_filter(reset_page=False)
            self._render_page()
        else:
            self._sync_selection()
            self._render_page()
        self._load_persisted_state(Path(self.app.config.roms_root))

    def _refresh_status_line(self) -> None:
        total = len(self._filtered_wantlist)
        raw_total = len(self._wantlist)
        total_pages = max(1, (total + self._PAGE_SIZE - 1) // self._PAGE_SIZE)
        if total == 0 and self._status.startswith("error:"):
            return
        search_note = (
            f" matched from {raw_total}"
            if self._filter.query and raw_total != total
            else ""
        )
        filters: list[str] = []
        if self._status_filter_key() != "all":
            filters.append(f"filter: {self._status_filter_label()}")
        if self._region_filter_label() != "All":
            filters.append(f"region: {self._region_filter_label()}")
        filter_note = f"  |  {'  '.join(filters)}" if filters else ""
        status = (
            f"{total} {'queued matches' if self._filter.queued_only else 'titles'}{search_note}{filter_note}  |  "
            f"page {self._page + 1}/{total_pages}  |  "
            f"queued: {len(self._include)}  excluded: {len(self._exclude)}"
        )
        self._set_status(status)

    def _set_status(self, msg: str) -> None:
        self._status = msg
        try:
            self.query_one("#status-line", Label).update(Text(msg))
        except NoMatches:
            # The status label may already be unmounted during teardown.
            return

    def _current_title(self) -> str | None:
        table: DataTable = self.query_one("#wantlist-table", DataTable)
        row = table.cursor_row
        start = self._page * self._PAGE_SIZE
        idx = start + row
        if 0 <= idx < len(self._filtered_wantlist):
            return self._filtered_wantlist[idx]
        return None

    def _apply_title_filter(self, *, reset_page: bool) -> None:
        self._filtered_wantlist = self._filter.apply(
            self._folded_titles,
            title_regions=self._title_regions,
            available_regions=self._available_regions,
            include=self._include,
            exclude=self._exclude,
            persisted_status=self._persisted_status,
        )
        if reset_page:
            self._page = 0
        self._page = min(
            self._page, max(0, (len(self._filtered_wantlist) - 1) // self._PAGE_SIZE)
        )

    def _flush_filter_render(self) -> None:
        if self._filter_timer is not None:
            self._filter_timer.stop()
            self._filter_timer = None
            if self._loaded and self.is_mounted:
                self._render_page()

    def on_input_changed(self, event: Input.Changed) -> None:
        if event.input.id != "wantlist-filter":
            return
        self._filter.query = event.value
        self._apply_title_filter(reset_page=True)
        if self._loaded:
            if self._filter_timer is not None:
                self._filter_timer.stop()
            self._filter_timer = self.set_timer(
                self._FILTER_DEBOUNCE_S, self._flush_filter_render
            )

    def on_input_submitted(self, event: Input.Submitted) -> None:
        if event.input.id == "wantlist-filter":
            self._flush_filter_render()
            self.query_one("#wantlist-table", DataTable).focus()

    def on_descendant_blur(self, event: DescendantBlur) -> None:
        if event.widget.id == "wantlist-filter":
            self._flush_filter_render()

    def action_focus_filter(self) -> None:
        self.query_one("#wantlist-filter", Input).focus()

    def action_cycle_status_filter(self) -> None:
        self._flush_filter_render()
        self._filter.cycle_status()
        self._apply_title_filter(reset_page=True)
        self._render_page()

    def action_cycle_region_filter(self) -> None:
        self._flush_filter_render()
        if not self._filter.cycle_region(self._available_regions):
            self.app.show_toast("No region tags found in this catalog.")
            return
        self._apply_title_filter(reset_page=True)
        self._render_page()

    def action_quick_select_top(self) -> None:
        self._flush_filter_render()
        self._sync_selection()
        candidates = [
            title
            for title in self._filtered_wantlist
            if not self._is_downloaded(title) and title not in self._exclude
        ]
        if not candidates:
            self.app.show_toast("No un-downloaded visible titles to select.")
            return
        chosen_n = 25
        for n in (25, 50, 100):
            top = candidates[:n]
            if any(title not in self._include for title in top):
                chosen_n = n
                break
            chosen_n = n
        selected = candidates[:chosen_n]
        added = sum(1 for title in selected if title not in self._include)
        self._include.update(selected)
        self._exclude.difference_update(selected)
        self._save_selection()
        self.app.show_toast(
            f"Queued Top {len(selected)} visible titles (+{added} new)."
        )

    def action_toggle_page(self) -> None:
        self._flush_filter_render()
        self._sync_selection()
        start = self._page * self._PAGE_SIZE
        page_titles = self._filtered_wantlist[start : start + self._PAGE_SIZE]
        if not page_titles:
            return
        if all(title in self._include for title in page_titles):
            self._include.difference_update(page_titles)
        else:
            self._include.update(page_titles)
            self._exclude.difference_update(page_titles)
        self._save_selection()

    def action_toggle_include(self) -> None:
        self._flush_filter_render()
        title = self._current_title()
        if title is None:
            return
        self._sync_selection()
        if title in self._include:
            self._include.discard(title)
        else:
            self._include.add(title)
            self._exclude.discard(title)
        self._save_selection()

    def action_toggle_exclude(self) -> None:
        self._flush_filter_render()
        title = self._current_title()
        if title is None:
            return
        self._sync_selection()
        if title in self._exclude:
            self._exclude.discard(title)
        else:
            self._exclude.add(title)
            self._include.discard(title)
        self._save_selection()

    def action_queued_only(self) -> None:
        self._flush_filter_render()
        self._filter.toggle_queued_only()
        self._apply_title_filter(reset_page=True)
        self._render_page()

    def action_select_filtered(self) -> None:
        self._flush_filter_render()
        self._sync_selection()
        self._apply_title_filter(reset_page=False)
        self._include.update(self._filtered_wantlist)
        self._exclude.difference_update(self._filtered_wantlist)
        self._save_selection()

    def action_clear_filtered(self) -> None:
        self._flush_filter_render()
        self._sync_selection()
        self._apply_title_filter(reset_page=False)
        self._include.difference_update(self._filtered_wantlist)
        self._save_selection()

    def check_action(self, action: str, parameters: tuple[object, ...]) -> bool | None:
        return not (
            isinstance(self.focused, Input)
            and action not in {"enter", "cancel", "focus_filter"}
        )

    def action_page_prev(self) -> None:
        self._flush_filter_render()
        if self._page > 0:
            self._page -= 1
            self._render_page()

    def action_page_next(self) -> None:
        self._flush_filter_render()
        total_pages = max(
            1, (len(self._filtered_wantlist) + self._PAGE_SIZE - 1) // self._PAGE_SIZE
        )
        if self._page < total_pages - 1:
            self._page += 1
            self._render_page()

    def action_refresh(self) -> None:
        """Force a fresh fetch: invalidate cache + re-kick the worker."""
        if self._loading:
            return
        self._flush_filter_render()
        self._wantlist = []
        self._folded_titles = []
        self._filtered_wantlist = []
        self._loaded = False
        self._page = 0
        self._render_page()
        self._begin_load(invalidate_first=True)

    def action_cancel(self) -> None:
        if isinstance(self.focused, Input):
            self._flush_filter_render()
            self.query_one("#wantlist-table", DataTable).focus()
        else:
            self.dismiss(None)

    def action_open_queue(self) -> None:
        from retrofetch.tui.screens.download_confirm import DownloadConfirmScreen

        self.app.push_screen(
            DownloadConfirmScreen(
                console_entry=self.console_entry,
                override=self.app.overrides.get(self.shortname),
            )
        )

    def action_enter(self) -> None:
        if isinstance(self.focused, Input):
            self._flush_filter_render()
            self.query_one("#wantlist-table", DataTable).focus()
            return
        self.action_open_queue()
