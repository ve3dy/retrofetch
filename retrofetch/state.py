"""Per-console JSON state persistence."""

from __future__ import annotations

import json
import logging
import secrets
import shutil
from dataclasses import dataclass, field
from dataclasses import fields as dataclass_fields
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Literal

from retrofetch._fs import atomic_write_text

STATE_VERSION = 2

GameStatus = Literal[
    "pending", "acquired", "unverified", "failed", "skipped", "cancelled"
]
TerminalOutcome = Literal["acquired", "failed", "skipped", "cancelled"]
TransferPhase = Literal["planned", "attached", "downloading", "finalizing", "terminal"]
VerificationStatus = Literal["verified", "unverified", "not_applicable"]

_log = logging.getLogger(__name__)


@dataclass
class GameAttempt:
    source: str
    result: str
    ts: str


@dataclass
class GameEntry:
    title: str
    status: GameStatus = "pending"
    source: str | None = None
    filename: str | None = None
    sha1: str | None = None
    crc32: str | None = None
    size_bytes: int | None = None
    attempts: list[GameAttempt] = field(default_factory=list)
    item_id: str | None = None
    provider: str | None = None
    infohash: str | None = None
    tag: str | None = None
    selected_file_ids: list[int] = field(default_factory=list)
    selected_paths: list[str] = field(default_factory=list)
    staging_path: str | None = None
    final_path: str | None = None
    selected_bytes: int | None = None
    completed_bytes: int = 0
    phase: TransferPhase | None = None
    outcome: TerminalOutcome | None = None
    verification: VerificationStatus | None = None


_GAME_ATTEMPT_FIELDS: tuple[str, ...] = tuple(
    f.name for f in dataclass_fields(GameAttempt)
)
_GAME_ENTRY_FIELDS: tuple[str, ...] = tuple(
    f.name for f in dataclass_fields(GameEntry)
)


@dataclass
class State:
    version: int = STATE_VERSION
    console: str = ""
    last_run: str | None = None
    games: list[GameEntry] = field(default_factory=list)
    _indexed_ids: list[int] | None = field(
        default=None, init=False, repr=False, compare=False
    )
    _by_item_id: dict[str, GameEntry] = field(
        default_factory=dict, init=False, repr=False, compare=False
    )
    _by_title: dict[str, GameEntry] = field(
        default_factory=dict, init=False, repr=False, compare=False
    )
    _by_title_unkeyed: dict[str, GameEntry] = field(
        default_factory=dict, init=False, repr=False, compare=False
    )


def _index_entry(state: State, entry: GameEntry) -> None:
    if entry.item_id is not None:
        state._by_item_id.setdefault(entry.item_id, entry)
    else:
        state._by_title_unkeyed.setdefault(entry.title, entry)
    state._by_title.setdefault(entry.title, entry)


def _ensure_index(state: State) -> None:
    indexed = state._indexed_ids
    games = state.games
    if (
        indexed is not None
        and len(indexed) == len(games)
        and all(id(entry) == eid for entry, eid in zip(games, indexed))
    ):
        return
    state._by_item_id = {}
    state._by_title = {}
    state._by_title_unkeyed = {}
    for entry in games:
        _index_entry(state, entry)
    state._indexed_ids = [id(entry) for entry in games]


def _serialize_game(game: GameEntry) -> dict[str, Any]:
    data: dict[str, Any] = {}
    for name in _GAME_ENTRY_FIELDS:
        value = getattr(game, name)
        if name == "attempts":
            data[name] = [
                {af: getattr(attempt, af) for af in _GAME_ATTEMPT_FIELDS}
                for attempt in value
            ]
        elif isinstance(value, list):
            data[name] = list(value)
        else:
            data[name] = value
    return data


def _serialize_state(state: State) -> dict[str, Any]:
    return {
        "version": state.version,
        "console": state.console,
        "last_run": state.last_run,
        "games": [_serialize_game(g) for g in state.games],
    }


def state_path(console: str, roms_root: Path) -> Path:
    return Path(roms_root) / console / ".retrofetch-state.json"


def _coerce_game(g: dict[str, Any]) -> GameEntry:
    attempts_raw = g.get("attempts", []) or []
    attempts = [GameAttempt(**a) for a in attempts_raw]
    status = g.get("status", "pending")
    outcome = g.get("outcome")
    verification = g.get("verification")
    if outcome is None:
        if status in ("acquired", "unverified"):
            outcome = "acquired"
        elif status in ("failed", "skipped", "cancelled"):
            outcome = status
    if verification is None:
        if status == "acquired":
            verification = "verified"
        elif status == "unverified":
            verification = "unverified"
        elif outcome is not None:
            verification = "not_applicable"
    size_bytes = g.get("size_bytes")
    return GameEntry(
        title=g["title"],
        status=status,
        source=g.get("source"),
        filename=g.get("filename"),
        sha1=g.get("sha1"),
        crc32=g.get("crc32"),
        size_bytes=size_bytes,
        attempts=attempts,
        item_id=g.get("item_id"),
        provider=g.get("provider", g.get("source")),
        infohash=g.get("infohash"),
        tag=g.get("tag"),
        selected_file_ids=list(g.get("selected_file_ids", []) or []),
        selected_paths=list(g.get("selected_paths", []) or []),
        staging_path=g.get("staging_path"),
        final_path=g.get("final_path"),
        selected_bytes=g.get("selected_bytes", size_bytes),
        completed_bytes=g.get(
            "completed_bytes", size_bytes if outcome == "acquired" and size_bytes else 0
        ),
        phase=g.get("phase", "terminal" if outcome is not None else None),
        outcome=outcome,
        verification=verification,
    )


def _move_corrupt_state(path: Path, console: str, exc: Exception) -> None:
    ts = int(datetime.now(timezone.utc).timestamp())
    corrupt = path.with_name(f"{path.name}.corrupt.{ts}.{secrets.token_hex(4)}")
    shutil.move(str(path), str(corrupt))
    _log.warning("Corrupt state for %s moved to %s: %s", console, corrupt, exc)


def load_state(console: str, roms_root: Path) -> State:
    path = state_path(console, roms_root)
    if not path.exists():
        return State(console=console)
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError) as exc:
        _move_corrupt_state(path, console, exc)
        return State(console=console)
    if not isinstance(raw, dict):
        _move_corrupt_state(
            path,
            console,
            TypeError(f"state root is {type(raw).__name__}, expected dict"),
        )
        return State(console=console)
    raw_games = raw.get("games", [])
    if not isinstance(raw_games, list):
        _move_corrupt_state(path, console, TypeError("games field is not a list"))
        return State(console=console)
    try:
        games: list[GameEntry] = []
        for g in raw_games:
            if not isinstance(g, dict):
                raise TypeError(
                    f"game entry is {type(g).__name__}, expected dict"
                )
            games.append(_coerce_game(g))
        version = int(raw.get("version", 1))
    except (KeyError, TypeError, ValueError) as exc:
        _move_corrupt_state(path, console, exc)
        return State(console=console)
    return State(
        version=version,
        console=str(raw.get("console", console)),
        last_run=raw.get("last_run"),
        games=games,
    )


def save_state(state: State, roms_root: Path) -> None:
    path = state_path(state.console, roms_root)
    state.version = STATE_VERSION
    state.last_run = datetime.now(timezone.utc).isoformat()
    payload = _serialize_state(state)
    atomic_write_text(
        path,
        json.dumps(payload, separators=(",", ":"), ensure_ascii=False),
        fsync=True,
    )


def update_game(state: State, title: str, **fields: Any) -> State:
    _ensure_index(state)
    item_id = fields.get("item_id")
    if item_id is not None:
        game = state._by_item_id.get(item_id)
        if game is None:
            game = state._by_title_unkeyed.get(title)
    else:
        game = state._by_title.get(title)
    if game is not None:
        old_item_id = game.item_id
        old_title = game.title
        for key, value in fields.items():
            setattr(game, key, value)
        if game.item_id != old_item_id or game.title != old_title:
            state._indexed_ids = None
        return state
    entry = GameEntry(title=title, **fields)
    state.games.append(entry)
    _index_entry(state, entry)
    if state._indexed_ids is not None:
        state._indexed_ids.append(id(entry))
    return state
