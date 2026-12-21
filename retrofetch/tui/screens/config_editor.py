"""Friendly runtime settings editor backed by config.yml."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import ClassVar

from ruamel.yaml.error import YAMLError
from textual.app import ComposeResult  # pyright: ignore[reportMissingImports]
from textual.binding import Binding  # pyright: ignore[reportMissingImports]
from textual.containers import (  # pyright: ignore[reportMissingImports]
    Horizontal,
    Vertical,
    VerticalScroll,
)
from textual.css.query import NoMatches
from textual.screen import Screen  # pyright: ignore[reportMissingImports]
from textual.widgets import (  # pyright: ignore[reportMissingImports]
    Button,
    Footer,
    Header,
    Input,
    Label,
    Select,
    Switch,
)

from retrofetch.config import Config, ConfigError, load_yaml_rt, save_config
from retrofetch.tui.screens.setup import select_directory
from retrofetch.wantlist_cache import invalidate_all

_EDITABLE_SCALARS = [
    ("roms_root", "Game download folder", "path"),
    ("bios_root", "BIOS folder", "path"),
    ("cache_dir", "Cache folder", "path"),
    ("default_limit", "Games per console (1..1000)", "int"),
    ("max_concurrent_downloads", "Simultaneous downloads (1..16)", "int"),
    ("region_priority", "Region priority (comma-separated)", "csv"),
    ("extract_archives", "Extract archives after download", "bool"),
    ("torrent_mode", "Torrent mode", "torrent_mode"),
    ("qbittorrent_path", "qBittorrent executable (optional)", "optional_path"),
    ("qbittorrent_url", "qBittorrent API URL", "string"),
]

_TORRENT_MODE_OPTIONS: list[tuple[str, str]] = [
    ("Managed (recommended)", "managed"),
    ("Existing qBittorrent", "existing"),
    ("Disabled", "disabled"),
]

_BROWSE_FIELDS = {
    "roms_root": ("cfg-browse-roms", "Choose games folder"),
    "bios_root": ("cfg-browse-bios", "Choose BIOS folder"),
}


class ConfigEditorScreen(Screen[bool]):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("ctrl+s", "save", "Save", show=True),
        Binding("escape", "cancel", "Cancel", show=True),
    ]

    def __init__(self, *, config_path: Path) -> None:
        super().__init__()
        self.config_path = config_path
        self._raw = None
        self._dirty = False
        self._loading = True

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Vertical(id="main-panel"):
            yield Label("Settings. Ctrl+S=save and apply, Esc=cancel.", id="cfg-title")
            yield Label("", id="cfg-status", markup=False)
            with VerticalScroll(id="cfg-form"):
                for field, label, kind in _EDITABLE_SCALARS:
                    yield Label(label, classes="cfg-field-label")
                    if kind == "bool":
                        yield Switch(id=f"cfg-{field}")
                    elif kind == "torrent_mode":
                        yield Select(
                            _TORRENT_MODE_OPTIONS,
                            allow_blank=False,
                            value="managed",
                            id=f"cfg-{field}",
                        )
                    elif field in _BROWSE_FIELDS:
                        btn_id, _title = _BROWSE_FIELDS[field]
                        with Horizontal(classes="cfg-path-row"):
                            yield Input(id=f"cfg-{field}", placeholder=field)
                            yield Button(
                                "Browse...",
                                id=btn_id,
                                classes="cfg-browse",
                                flat=True,
                            )
                    else:
                        yield Input(id=f"cfg-{field}", placeholder=field)
        yield Footer()

    def on_mount(self) -> None:
        if self.config_path.exists():
            try:
                self._raw = load_yaml_rt(self.config_path)
            except (ConfigError, OSError, YAMLError):
                self._raw = {}
        if self._raw is None:
            self._raw = {}
        config = self.app.config  # pyright: ignore[reportAttributeAccessIssue]
        for field, _label, kind in _EDITABLE_SCALARS:
            raw_value = getattr(config, field)
            if kind == "bool":
                self.query_one(f"#cfg-{field}", Switch).value = bool(raw_value)
            elif kind == "torrent_mode":
                mode = str(raw_value)
                if mode not in {"managed", "existing", "disabled"}:
                    mode = "managed"
                self.query_one(f"#cfg-{field}", Select).value = mode
            elif kind == "csv":
                value = ",".join(str(part) for part in raw_value)
                self.query_one(f"#cfg-{field}", Input).value = value
            else:
                value = "" if raw_value is None else str(raw_value)
                self.query_one(f"#cfg-{field}", Input).value = value
        self._dirty = False
        self._loading = False
        self._set_status("")

    def _mark_dirty(self) -> None:
        if not self._loading:
            self._dirty = True
            self._set_status("unsaved changes")

    def on_input_changed(self, event: Input.Changed) -> None:
        input_id = event.input.id
        if input_id and input_id.startswith("cfg-"):
            self._mark_dirty()

    def on_switch_changed(self, event: Switch.Changed) -> None:
        switch_id = event.switch.id
        if switch_id and switch_id.startswith("cfg-"):
            self._mark_dirty()

    def on_select_changed(self, event: Select.Changed) -> None:
        select_id = event.select.id
        if select_id and select_id.startswith("cfg-"):
            self._mark_dirty()

    async def on_button_pressed(self, event: Button.Pressed) -> None:
        if event.button.id == "cfg-browse-roms":
            await self._browse_for("#cfg-roms_root", "Choose games folder")
        elif event.button.id == "cfg-browse-bios":
            await self._browse_for("#cfg-bios_root", "Choose BIOS folder")

    async def _browse_for(self, input_id: str, title: str) -> None:
        field = self.query_one(input_id, Input)
        initial_dir = field.value
        try:
            selected = await asyncio.to_thread(
                select_directory, initial_dir=initial_dir, title=title
            )
        except RuntimeError as exc:
            if self.is_mounted:
                self._set_status(f"{exc}. Type the path manually.")
                field.focus()
            return
        if not self.is_mounted:
            return
        if selected:
            field.value = selected
            self._mark_dirty()
        field.focus()

    def _absolute(self, value: str) -> str:
        path = Path(value).expanduser()
        if not path.is_absolute():
            path = self.config_path.parent / path
        return path.resolve().as_posix()

    def action_save(self) -> None:
        if self._raw is None:
            self._set_status("settings are not loaded")
            return
        candidate = self._raw.copy()
        current = self.app.config  # pyright: ignore[reportAttributeAccessIssue]
        for field, _label, kind in _EDITABLE_SCALARS:
            if kind == "bool":
                candidate[field] = bool(self.query_one(f"#cfg-{field}", Switch).value)
                continue
            if kind == "torrent_mode":
                selected_mode = self.query_one(f"#cfg-{field}", Select).value
                val = str(selected_mode) if selected_mode is not None else ""
                if val not in {"managed", "existing", "disabled"}:
                    self._set_status(
                        "torrent_mode must be managed, existing, or disabled"
                    )
                    return
                candidate[field] = val
                continue
            val = self.query_one(f"#cfg-{field}", Input).value.strip()
            if kind == "int":
                try:
                    candidate[field] = int(val)
                except ValueError:
                    self._set_status(f"{field} must be a number")
                    return
            elif kind == "path":
                if not val:
                    self._set_status(f"{field} must not be empty")
                    return
                if val != str(getattr(current, field)):
                    candidate[field] = self._absolute(val)
            elif kind == "optional_path":
                old = getattr(current, field)
                old_text = "" if old is None else str(old)
                if val != old_text:
                    candidate[field] = self._absolute(val) if val else None
            elif kind == "csv":
                values = [part.strip() for part in val.split(",") if part.strip()]
                if not values:
                    self._set_status("region_priority must not be empty")
                    return
                candidate[field] = values
            else:
                candidate[field] = val
        try:
            validated = Config(**candidate)
            validated.roms_root.mkdir(parents=True, exist_ok=True)
            validated.bios_root.mkdir(parents=True, exist_ok=True)
            validated.cache_dir.mkdir(parents=True, exist_ok=True)
            validated.log_file.parent.mkdir(parents=True, exist_ok=True)
            save_config(self.config_path, candidate)
        except (OSError, ValueError, YAMLError) as exc:
            self._set_status(f"save failed: {exc}")
        else:
            if validated.region_priority != current.region_priority:
                invalidate_all(validated.cache_dir)
            self.app.config = validated  # pyright: ignore[reportAttributeAccessIssue]
            self.dismiss(True)

    def action_cancel(self) -> None:
        self.dismiss(False)

    def _set_status(self, message: str) -> None:
        try:
            marker = "* " if self._dirty and message else ""
            self.query_one("#cfg-status", Label).update(marker + message)
        except NoMatches:
            return
