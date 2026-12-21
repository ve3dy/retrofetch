"""Coverage viewer screen — async compute + DataTable + markdown export."""
from __future__ import annotations

import asyncio
import logging
from pathlib import Path
from typing import Any, ClassVar, cast

from rich.text import Text
from textual import (
    work,  # pyright: ignore[reportMissingImports, reportAttributeAccessIssue]
)
from textual.app import ComposeResult  # pyright: ignore[reportMissingImports]
from textual.binding import Binding  # pyright: ignore[reportMissingImports]
from textual.containers import Vertical  # pyright: ignore[reportMissingImports]
from textual.screen import Screen  # pyright: ignore[reportMissingImports]
from textual.widgets import (  # pyright: ignore[reportMissingImports]
    DataTable,
    Footer,
    Header,
    Label,
)

from retrofetch.config import resolve_data_path
from retrofetch.coverage import ConsoleCoverage, CoverageReport, compute_coverage
from retrofetch.report import write_coverage_markdown
from retrofetch.tui.messages import CoverageReady
from retrofetch.tui.status_presentation import present_coverage_count

logger = logging.getLogger(__name__)

_SORT_MODES: tuple[tuple[str, str], ...] = (
    ("console", "Console"),
    ("pct", "Coverage %"),
    ("failed", "Failed"),
)
_TOTAL_ROW_KEY = "__total__"


class CoverageScreen(Screen[None]):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("enter", "open_console", "Browse", show=True, priority=True),
        Binding("s", "cycle_sort", "Sort", show=True),
        Binding("r", "refresh", "Refresh", show=True),
        Binding("e", "export", "Export", show=True),
        Binding("escape", "back", "Back", show=True),
    ]

    def __init__(self) -> None:
        super().__init__()
        self._report: CoverageReport | None = None
        self._sort_idx = 0
        self._row_consoles: list[str | None] = []

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Vertical(id="main-panel"):
            yield Label(
                "Coverage (computing...). Enter=browse, s=sort, r=refresh, e=export, Esc=back.",
                id="cov-title",
                markup=False,
            )
            yield DataTable(id="coverage-table")
        yield Footer()

    def on_mount(self) -> None:
        table: DataTable = self.query_one("#coverage-table", DataTable)
        table.add_columns(
            "Console", "Class", "Target", "Acquired", "Unverified", "Failed", "% Complete"
        )
        table.cursor_type = "row"
        table.focus()
        self._kick_compute()

    @work(thread=True, exclusive=True, group="coverage")
    def _kick_compute(self) -> None:
        try:
            consoles_yml_path = resolve_data_path("consoles.yml")
            roms_root = self.app.config.roms_root  # pyright: ignore[reportAttributeAccessIssue]
            report = compute_coverage(consoles_yml_path, roms_root)
        except Exception as exc:
            logger.exception("Coverage compute failed: %s", type(exc).__name__, exc_info=False)
            self.app.call_from_thread(self._show_error, str(exc))
            return
        self.post_message(CoverageReady(report))

    def _show_error(self, message: str) -> None:
        if not self.is_mounted:
            return
        self.query_one("#cov-title", Label).update(
            f"Coverage failed: {message}. Press r to retry or Esc to go back."
        )

    def _sorted_consoles(self, items: list[ConsoleCoverage]) -> list[ConsoleCoverage]:
        mode = _SORT_MODES[self._sort_idx][0]
        if mode == "pct":
            return sorted(
                items,
                key=lambda c: (
                    -(0.0 if c.target == 0 else (c.acquired / c.target)),
                    c.shortname,
                ),
            )
        if mode == "failed":
            return sorted(items, key=lambda c: (-c.failed, c.shortname))
        return sorted(items, key=lambda c: c.shortname)

    def _render_report(self) -> None:
        if self._report is None:
            return
        table: DataTable = self.query_one("#coverage-table", DataTable)
        table.clear()
        self._row_consoles.clear()
        tot_target = tot_acq = tot_unv = tot_fail = 0
        for c in self._sorted_consoles(list(self._report.by_console)):
            target = c.target
            pct = 0.0 if target == 0 else (100.0 * c.acquired / target)
            tot_target += target
            tot_acq += c.acquired
            tot_unv += c.unverified
            tot_fail += c.failed
            table.add_row(
                c.shortname,
                c.class_,
                str(target),
                present_coverage_count(c.acquired, "acquired"),
                present_coverage_count(c.unverified, "unverified"),
                present_coverage_count(c.failed, "failed"),
                f"{pct:.1f}%",
                key=c.shortname,
            )
            self._row_consoles.append(c.shortname)
        tot_pct = 0.0 if tot_target == 0 else (100.0 * tot_acq / tot_target)
        table.add_row(
            Text("Total", style="bold"),
            Text("—", style="dim"),
            Text(str(tot_target), style="bold"),
            present_coverage_count(tot_acq, "acquired", bold=True),
            present_coverage_count(tot_unv, "unverified", bold=True),
            present_coverage_count(tot_fail, "failed", bold=True),
            Text(f"{tot_pct:.1f}%", style="bold"),
            key=_TOTAL_ROW_KEY,
        )
        self._row_consoles.append(None)
        sort_label = _SORT_MODES[self._sort_idx][1]
        self.query_one("#cov-title", Label).update(
            f"Coverage: {len(self._report.by_console)} consoles (sort: {sort_label}). Enter=browse, s=sort, r=refresh, e=export."
        )

    def on_coverage_ready(self, message: CoverageReady) -> None:
        if not self.is_mounted:
            return
        self._report = message.report
        self._render_report()

    def action_cycle_sort(self) -> None:
        self._sort_idx = (self._sort_idx + 1) % len(_SORT_MODES)
        self._render_report()

    def action_refresh(self) -> None:
        self.query_one("#cov-title", Label).update("Coverage (refreshing...)...")
        self._kick_compute()

    def action_open_console(self) -> None:
        table: DataTable = self.query_one("#coverage-table", DataTable)
        row = table.cursor_row
        if not (0 <= row < len(self._row_consoles)):
            return
        shortname = self._row_consoles[row]
        if not shortname:
            return
        app = cast(Any, self.app)
        consoles = app.consoles_yml.get("consoles", []) or []
        entry = next(
            (c for c in consoles if str(c.get("shortname", "")) == shortname),
            None,
        )
        if entry is None:
            return
        from retrofetch.tui.screens.wantlist import WantlistScreen

        app.push_screen(
            WantlistScreen(
                console_entry=entry,
                override=app.overrides.get(shortname),
            )
        )

    async def action_export(self) -> None:
        if self._report is None:
            return
        out = Path.cwd() / "coverage.md"
        try:
            await asyncio.to_thread(write_coverage_markdown, self._report, out)
        except OSError as exc:
            self.query_one("#cov-title", Label).update(f"Export failed: {exc}.")
            return
        self.query_one("#cov-title", Label).update(
            f"Exported to {out}. Enter=browse, s=sort, r=refresh, e=export."
        )

    def action_back(self) -> None:
        self.dismiss(None)
