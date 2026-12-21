"""Regression and behavior tests for architectural, performance, CLI, and TUI improvements."""

from __future__ import annotations

import asyncio
import hashlib
import json
import threading
import time
import zipfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import httpx
import pytest
from textual.widgets import DataTable, Input, Label
from typer.testing import CliRunner

import retrofetch.cli as cli_mod
import retrofetch.wantlist_cache as wc_mod
from retrofetch.catalog import (
    CatalogFile,
    build_catalog,
    parse_nointro_name,
    strip_disc_marker,
)
from retrofetch.config import (
    Config,
    ConsoleOverride,
    atomic_write_text,
    is_supported_class,
    load_consoles,
)
from retrofetch.dat import (
    GameEntry as DatGameEntry,
)
from retrofetch.dat import (
    Rom,
    load_dat_index,
    verify_file,
    verify_hashes,
    verify_zip_member,
)
from retrofetch.dat_fetch import find_dat_for_console
from retrofetch.downloader import download_game, stream_http_download
from retrofetch.events import EventBus
from retrofetch.report import generate_coverage_report
from retrofetch.sources import DownloadCandidate, SourceUnavailable
from retrofetch.sources._cloudflare_base import health as cf_health
from retrofetch.sources._switch_archive import SwitchArchiveSource
from retrofetch.state import (
    GameEntry,
    State,
    load_state,
    save_state,
    state_path,
    update_game,
)
from retrofetch.tui.app import RetrofetchApp
from retrofetch.tui.downloads import DownloadSession, format_progress_bar
from retrofetch.tui.messages import GameDone, GameFailed, GameUnverified
from retrofetch.tui.screens.coverage import CoverageScreen
from retrofetch.tui.screens.download_confirm import DownloadConfirmScreen
from retrofetch.tui.screens.download_progress import DownloadProgressScreen
from retrofetch.tui.screens.global_search import GlobalSearchScreen
from retrofetch.tui.screens.state import StateScreen
from retrofetch.tui.screens.wantlist import WantlistScreen
from retrofetch.wantlist_cache import (
    CachedWantlist,
    get_or_fetch_wantlist,
    invalidate_all,
    load_cached,
    save_cached,
)


def _cached(console: str, titles: list[str]) -> CachedWantlist:
    return CachedWantlist(
        console=console,
        titles=titles,
        cached_at=datetime.now(timezone.utc),
        ttl_hours=24,
    )


# ---------------------------------------------------------------------------
# Core foundations
# ---------------------------------------------------------------------------


def test_catalog_unlicensed_uses_word_boundaries() -> None:
    assert not parse_nointro_name("Unlockable Heroes (USA).zip").is_unlicensed_variant
    assert not parse_nointro_name("Demolition Derby (USA).zip").is_unlicensed_variant
    assert parse_nointro_name("Action 52 (USA) (Unl).zip").is_unlicensed_variant
    assert parse_nointro_name("Super Demo World (USA) (Demo).zip").is_unlicensed_variant
    assert (
        strip_disc_marker("Final Fantasy VII (Disc 1) (USA)")
        == "Final Fantasy VII (USA)"
    )

    files = [
        CatalogFile("Demolition Derby (USA).zip", "https://example.invalid/d.zip", 10),
        CatalogFile("Unlockable Heroes (USA).zip", "https://example.invalid/u.zip", 10),
    ]
    catalog = build_catalog(files, region_priority=["USA"], exclude_keywords=[])
    assert [g.title for g in catalog] == ["Demolition Derby", "Unlockable Heroes"]


def test_find_dat_for_console_handles_alias_cycle(tmp_path: Path) -> None:
    consoles_yml = {
        "consoles": [
            {"shortname": "a", "class": "A", "region_alias_of": "b"},
            {"shortname": "b", "class": "A", "region_alias_of": "a"},
        ]
    }
    assert find_dat_for_console("a", consoles_yml, dats_dir=tmp_path) is None
    assert is_supported_class("A")
    assert not is_supported_class("D")


def test_state_index_consistency_and_non_dict_quarantine(tmp_path: Path) -> None:
    state = State(console="nes")
    update_game(state, "Mario", status="pending", item_id="id-1")
    update_game(state, "Mario", status="pending", item_id="id-2")
    assert len(state.games) == 2
    update_game(state, "Mario", status="acquired", item_id="id-1")
    assert len(state.games) == 2
    by_id = {g.item_id: g for g in state.games}
    assert by_id["id-1"].status == "acquired"
    assert by_id["id-2"].status == "pending"

    # Non-dict JSON root must be quarantined rather than crashing
    path = state_path("nes", tmp_path)
    atomic_write_text(path, "[1, 2, 3]\n")
    recovered = load_state("nes", tmp_path)
    assert recovered.console == "nes"
    assert recovered.games == []
    assert not path.exists()
    assert list(path.parent.glob(".retrofetch-state.json.corrupt.*"))


def test_dat_index_cache_invalidation_and_zip_verification(tmp_path: Path) -> None:
    dat_file = tmp_path / "test.dat"
    payload = b"hello retrofetch rom"
    sha1 = hashlib.sha1(payload).hexdigest()
    dat_file.write_text(
        f"""<?xml version="1.0"?>
<datafile>
  <game name="Sample (USA)">
    <description>Sample (USA)</description>
    <rom name="Sample (USA).nes" size="{len(payload)}" sha1="{sha1.upper()}"/>
  </game>
</datafile>
""",
        encoding="utf-8",
    )
    idx1 = load_dat_index(dat_file)
    idx2 = load_dat_index(dat_file)
    assert idx1 is idx2
    rom = idx1.roms_by_name["Sample (USA).nes"]
    assert rom.sha1 == sha1

    # Verify via verify_hashes without re-reading disk
    res = verify_hashes(len(payload), rom, sha1=sha1)
    assert res.matched

    # Verify zip member via shared helper
    archive = tmp_path / "Sample (USA).zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("Sample (USA).nes", payload)
    status, reason, zres = verify_zip_member(archive, rom)
    assert status == "verified"
    assert reason is None
    assert zres is not None and zres.matched

    # Rewriting DAT invalidates cached index
    dat_file.write_text(
        dat_file.read_text(encoding="utf-8") + "\n<!-- changed -->\n",
        encoding="utf-8",
    )
    idx3 = load_dat_index(dat_file)
    assert idx3 is not idx1


def test_wantlist_memory_cache_hit_and_invalidation(tmp_path: Path) -> None:
    save_cached(tmp_path, _cached("snes", ["Chrono Trigger (USA).zip"]))
    first = load_cached(tmp_path, "snes")
    second = load_cached(tmp_path, "snes")
    assert first is not None and second is not None
    assert first.titles == ["Chrono Trigger (USA).zip"]
    assert second.titles == ["Chrono Trigger (USA).zip"]

    # Overwriting on disk invalidates memory cache
    save_cached(tmp_path, _cached("snes", ["EarthBound (USA).zip"]))
    third = load_cached(tmp_path, "snes")
    assert third is not None and third.titles == ["EarthBound (USA).zip"]

    invalidate_all(tmp_path)
    assert load_cached(tmp_path, "snes") is None


def test_warm_cache_read_does_not_block_on_background_force_refresh(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    save_cached(tmp_path, _cached("snes", ["Chrono Trigger (USA).zip"]))
    entered = threading.Event()
    release = threading.Event()

    def slow_get_wantlist(**kwargs: Any) -> list[str]:
        _ = kwargs
        entered.set()
        release.wait(timeout=5.0)
        return ["EarthBound (USA).zip"]

    monkeypatch.setattr(wc_mod._ranker, "get_wantlist", slow_get_wantlist)
    cfg = Config(roms_root=tmp_path / "roms", cache_dir=tmp_path)
    entry: dict[str, object] = {"shortname": "snes", "class": "A"}

    bg = threading.Thread(
        target=get_or_fetch_wantlist,
        kwargs={
            "console_entry": entry,
            "overrides": None,
            "config": cfg,
            "limit": 0,
            "force_refresh": True,
        },
        daemon=True,
    )
    bg.start()
    assert entered.wait(timeout=2.0)

    # Non-refresh read must immediately return the warm cache instead of blocking
    t0 = time.monotonic()
    titles, from_cache = get_or_fetch_wantlist(
        console_entry=entry,
        overrides=None,
        config=cfg,
        limit=0,
        force_refresh=False,
    )
    elapsed = time.monotonic() - t0
    assert from_cache is True
    assert titles == ["Chrono Trigger (USA).zip"]
    assert elapsed < 0.5

    release.set()
    bg.join(timeout=2.0)


def test_report_escapes_pipe_characters(tmp_path: Path) -> None:
    consoles_path = tmp_path / "consoles.yml"
    consoles_path.write_text(
        "consoles:\n  - shortname: 'tst|pipe'\n    display_name: Test\n    class: A\n",
        encoding="utf-8",
    )
    out = generate_coverage_report(consoles_path, tmp_path / "roms", tmp_path / "cov.md")
    text = out.read_text(encoding="utf-8")
    assert r"tst\|pipe" in text


# ---------------------------------------------------------------------------
# Download pipeline
# ---------------------------------------------------------------------------


def test_download_game_single_pass_hash_and_pause_resume(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    payload = b"single-pass-hash-payload-" * 4096
    sha1 = hashlib.sha1(payload).hexdigest()
    pause_event = threading.Event()
    paused_hit = threading.Event()

    class _PausingStream(httpx.SyncByteStream):
        def __iter__(self):
            yield payload[:65536]
            pause_event.set()
            paused_hit.set()
            yield payload[65536:]

    transport = httpx.MockTransport(
        lambda _req: httpx.Response(
            200, headers={"Content-Length": str(len(payload))}, stream=_PausingStream()
        )
    )
    real_client = httpx.Client
    monkeypatch.setattr(
        "retrofetch.downloader.httpx.Client",
        lambda **kwargs: real_client(transport=transport, **kwargs),
    )

    hash_file_calls = 0
    real_verify = verify_file

    def tracking_verify(path, expected_rom, *, precomputed_hashes=None):
        nonlocal hash_file_calls
        if precomputed_hashes is None:
            hash_file_calls += 1
        return real_verify(path, expected_rom, precomputed_hashes=precomputed_hashes)

    monkeypatch.setattr("retrofetch.downloader.verify_file", tracking_verify)

    class _HttpSource:
        name = "test-http"

        def download(
            self, candidate, dest_dir: Path, *, event_bus: EventBus | None = None
        ) -> Path:
            return stream_http_download(
                candidate.url,
                dest_dir / candidate.filename,
                event_bus=event_bus,
                source_name=self.name,
            ).path

    def _unpause() -> None:
        assert paused_hit.wait(timeout=5)
        time.sleep(0.05)
        pause_event.clear()

    t = threading.Thread(target=_unpause, daemon=True)
    t.start()

    state = State(console="snes")
    game = DatGameEntry(
        name="Game",
        description="Game",
        category=None,
        roms=[Rom(name="Game.sfc", size=len(payload), sha1=sha1)],
    )
    result = download_game(
        _HttpSource(),
        DownloadCandidate("https://example.invalid/Game.sfc", "Game.sfc", "test-http"),
        tmp_path,
        game,
        "Game",
        state,
        console="snes",
        pause_event=pause_event,
    )
    t.join(timeout=5)
    assert result.status == "acquired"
    assert hash_file_calls == 0
    assert (tmp_path / "Game.sfc").read_bytes() == payload


def test_switch_archive_non_retryable_error_does_not_trip_health() -> None:
    class _DummySwitch(SwitchArchiveSource):
        name = "dummy_switch_health_test"
        base_url = "https://example.invalid/"
        consoles = ("switch",)
        allowed_hosts = ("example.invalid",)

        def _request(self, method: str, url: str, **kwargs: Any):
            del method, url, kwargs
            raise SourceUnavailable("not found", retryable=False)

    src = _DummySwitch({"shortname": "switch"})
    tracker = cf_health(src.name)
    before = tracker.consecutive_failures
    with pytest.raises(SourceUnavailable):
        src._get("https://example.invalid/missing")
    assert tracker.consecutive_failures == before


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def test_cli_consoles_and_validation_flags(tmp_path: Path) -> None:
    cfg_path = tmp_path / "config.yml"
    cfg_path.write_text(
        f"roms_root: {tmp_path / 'ROMs'}\nbios_root: {tmp_path / 'BIOS'}\n"
        f"cache_dir: {tmp_path / '.cache'}\nlog_file: {tmp_path / 'rf.log'}\n",
        encoding="utf-8",
    )
    runner = CliRunner()

    res_consoles = runner.invoke(
        cli_mod.app, ["consoles", "--class", "A", "--config", str(cfg_path)]
    )
    assert res_consoles.exit_code == 0
    assert "nes" in res_consoles.stdout.lower()

    res_bad_limit = runner.invoke(
        cli_mod.app,
        ["download", "--console", "nes", "--limit", "0", "--config", str(cfg_path)],
    )
    assert res_bad_limit.exit_code == 2

    res_bad_verify = runner.invoke(
        cli_mod.app,
        ["verify", "--console", "nonexistent_xyz", "--config", str(cfg_path)],
    )
    assert res_bad_verify.exit_code == 2

    res_bad_bios = runner.invoke(
        cli_mod.app,
        ["bios", "--console", "nonexistent_xyz", "--config", str(cfg_path)],
    )
    assert res_bad_bios.exit_code == 2

    res_json_report = runner.invoke(
        cli_mod.app,
        ["report", "--format", "json", "--console", "nes", "--config", str(cfg_path)],
    )
    assert res_json_report.exit_code == 0
    parsed = json.loads(res_json_report.stdout)
    assert isinstance(parsed, dict)
    assert [c["shortname"] for c in parsed["consoles"]] == ["nes"]


# ---------------------------------------------------------------------------
# TUI screens & UX flows
# ---------------------------------------------------------------------------


def _make_tui_app(
    tmp_path: Path,
    consoles: list[dict[str, Any]],
    overrides: dict[str, ConsoleOverride] | None = None,
) -> RetrofetchApp:
    cfg = Config(
        roms_root=tmp_path / "ROMs",
        bios_root=tmp_path / "BIOS",
        cache_dir=tmp_path / ".cache",
        log_file=tmp_path / "rf.log",
    )
    return RetrofetchApp(
        config=cfg,
        config_path=tmp_path / "config.yml",
        overrides_path=tmp_path / "overrides.yml",
        consoles_yml={"consoles": consoles},
        overrides=overrides or {},
    )


def test_wantlist_filters_top_n_and_state_badges(tmp_path: Path) -> None:
    consoles: list[dict[str, Any]] = [
        {
            "shortname": "snes",
            "display_name": "Super Nintendo",
            "class": "A",
            "minerva_path": "No-Intro/SNES",
        }
    ]
    override = ConsoleOverride()
    app = _make_tui_app(tmp_path, consoles, overrides={"snes": override})
    save_cached(
        app.config.cache_dir,
        _cached(
            "snes",
            [
                "Chrono Trigger (USA).zip",
                "Super Metroid (Europe).zip",
                "EarthBound (USA).zip",
                "Secret of Mana (Japan).zip",
            ],
        ),
    )
    st = State(
        console="snes",
        games=[GameEntry(title="Chrono Trigger (USA).zip", status="acquired")],
    )
    save_state(st, app.config.roms_root)

    async def run() -> None:
        async with app.run_test(size=(120, 32)) as pilot:
            screen = WantlistScreen(console_entry=consoles[0], override=override)
            await app.push_screen(screen)
            await pilot.pause(0.25)
            table = screen.query_one("#wantlist-table", DataTable)
            assert table.row_count == 4

            # Top-N quick select skips already-downloaded titles
            await pilot.press("t")
            await pilot.pause()
            assert len(app.overrides["snes"].include) == 3
            assert "Chrono Trigger (USA).zip" not in app.overrides["snes"].include

            # Region filter cycles to USA (2 games: Chrono Trigger + EarthBound)
            await pilot.press("R")
            await pilot.pause()
            assert table.row_count == 2

            # Status filter cycles: Not downloaded -> Queued -> Downloaded
            await pilot.press("f")  # Not downloaded (EarthBound)
            await pilot.pause()
            assert table.row_count == 1
            await pilot.press("f")  # Queued (EarthBound)
            await pilot.pause()
            assert table.row_count == 1
            await pilot.press("f")  # Downloaded (Chrono Trigger)
            await pilot.pause()
            assert table.row_count == 1

    asyncio.run(run())


def test_global_search_modal_queues_and_jumps(tmp_path: Path) -> None:
    consoles: list[dict[str, Any]] = [
        {
            "shortname": "nes",
            "display_name": "NES",
            "class": "A",
            "minerva_path": "No-Intro/NES",
        },
        {
            "shortname": "snes",
            "display_name": "SNES",
            "class": "A",
            "minerva_path": "No-Intro/SNES",
        },
    ]
    app = _make_tui_app(tmp_path, consoles)
    save_cached(app.config.cache_dir, _cached("nes", ["Super Mario Bros. (USA).zip"]))
    save_cached(app.config.cache_dir, _cached("snes", ["Super Metroid (USA).zip"]))

    async def run() -> None:
        async with app.run_test(size=(120, 32)) as pilot:
            await pilot.press("ctrl+k")
            await pilot.pause(0.25)
            assert isinstance(app.screen, GlobalSearchScreen)
            modal = app.screen
            inp = modal.query_one("#global-search-input", Input)
            inp.value = "Metroid"
            await pilot.pause(0.2)
            table = modal.query_one("#global-search-table", DataTable)
            assert table.row_count == 1
            table.focus()
            await pilot.press("space")
            await pilot.pause()
            assert "Super Metroid (USA).zip" in app.overrides["snes"].include
            await pilot.press("enter")
            await pilot.pause(0.15)
            assert isinstance(app.screen, WantlistScreen)
            assert app.screen.shortname == "snes"

    asyncio.run(run())


def test_download_progress_unverified_failed_and_confirm_clear(tmp_path: Path) -> None:
    consoles: list[dict[str, Any]] = [
        {
            "shortname": "snes",
            "display_name": "SNES",
            "class": "A",
            "minerva_path": "No-Intro/SNES",
        }
    ]
    override = ConsoleOverride(include=["A", "B"])
    app = _make_tui_app(tmp_path, consoles, overrides={"snes": override})
    assert format_progress_bar(50, 100, width=10) == "█████░░░░░ 50%"

    session = DownloadSession(consoles[0], ["Good", "Unver", "Bad"])
    session.apply(GameDone("Good", "minerva_http", 1024, "abc"))
    session.apply(GameUnverified("Unver", "minerva_http", "no DAT"))
    session.apply(GameFailed("Bad", "timeout"))
    session.running = False
    app.download_session = session

    async def run() -> None:
        async with app.run_test(size=(120, 32)) as pilot:
            prog = DownloadProgressScreen()
            await app.push_screen(prog)
            await pilot.pause(0.15)
            labels = [
                str(lbl.render()) for lbl in prog.query("#progress-completed Label")
            ]
            assert any(t.startswith("UNVERIFIED: Unver") for t in labels)
            assert any(t.startswith("FAILED: Bad") for t in labels)
            assert any(t.startswith("DOWNLOADED: Good") for t in labels)

            confirm = DownloadConfirmScreen(
                console_entry=consoles[0], override=override
            )
            await app.push_screen(confirm)
            await pilot.pause(0.1)
            await pilot.press("c")
            await pilot.pause()
            assert app.overrides["snes"].include == []

    asyncio.run(run())


def test_state_and_coverage_screens_filter_and_sort(tmp_path: Path) -> None:
    consoles = load_consoles().get("consoles", [])[:3]
    app = _make_tui_app(tmp_path, consoles)
    short = str(consoles[0]["shortname"])
    save_state(
        State(
            console=short,
            games=[
                GameEntry(
                    title="Alpha",
                    status="acquired",
                    outcome="acquired",
                    verification="verified",
                ),
                GameEntry(
                    title="Beta",
                    status="failed",
                    outcome="failed",
                    verification="not_applicable",
                ),
            ],
        ),
        app.config.roms_root,
    )

    async def run() -> None:
        async with app.run_test(size=(120, 32)) as pilot:
            st_screen = StateScreen(console_entry=consoles[0])
            await app.push_screen(st_screen)
            await pilot.pause(0.25)
            st_table = st_screen.query_one("#state-table", DataTable)
            assert st_table.row_count == 2
            await pilot.press("f")  # Verified
            await pilot.pause()
            assert st_table.row_count == 1
            await pilot.press("R")  # Queue failed
            await pilot.pause()
            assert "Beta" in app.overrides[short].include

            cov = CoverageScreen()
            await app.push_screen(cov)
            await pilot.pause(0.25)
            cov_table = cov.query_one("#coverage-table", DataTable)
            assert cov_table.row_count >= 2  # consoles + Total row
            await pilot.press("s")
            await pilot.pause()
            assert isinstance(cov.query_one("#cov-title", Label), Label)

    asyncio.run(run())
