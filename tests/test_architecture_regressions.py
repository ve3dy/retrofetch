"""Regression tests for architectural contracts, security/integrity guards, and UX fixes."""

from __future__ import annotations

import hashlib
import io
import json
import os
import sys
import threading
import zipfile
import zlib
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

import httpx
import pytest
from rich.console import Console

from retrofetch._fs import atomic_write_text
from retrofetch.cli_display import LiveDownloadDisplay, verbose_formatter
from retrofetch.config import Config
from retrofetch.coverage import ConsoleCoverage, CoverageReport, filter_coverage_report
from retrofetch.dat import (
    FileHashes,
    Rom,
    StreamHasher,
    load_dat_index,
    verify_file,
    verify_zip_member,
)
from retrofetch.events import GameDoneEvent, GameStartEvent
from retrofetch.http import (
    HostRateLimiter,
    active_http_client,
    active_stop_event,
    pop_transfer_hashes,
    stash_transfer_hashes,
    transfer_context,
)
from retrofetch.organizer import place_file
from retrofetch.report import write_coverage_json, write_coverage_markdown
from retrofetch.sources import DownloadCandidate, SourceUnavailable
from retrofetch.sources.bios import BiosCatalog, BiosFile, BiosSource
from retrofetch.sources.registry import (
    SOURCE_SPECS_BY_NAME,
    available_sources,
    has_browse_provider,
    is_authoritative_empty,
    is_torrent_source,
)
from retrofetch.sources.romsretro import RomsretroSource
from retrofetch.state import State, load_state, update_game
from retrofetch.transfer import finalize_staged_candidate, stream_http_download
from retrofetch.tui.screens.wantlist import WantlistFilter
from retrofetch.wantlist_cache import (
    _MEM_CACHE,
    CachedWantlist,
    invalidate_all,
    load_cached,
    save_cached,
)


def test_atomic_write_text_writes_replaces_and_leaves_no_tmp(tmp_path: Path) -> None:
    target = tmp_path / "nested" / "data.json"
    st1 = atomic_write_text(target, '{"v": 1}\n', mode=0o600)
    assert target.read_text(encoding="utf-8") == '{"v": 1}\n'
    assert st1.st_size == len(b'{"v": 1}\n')
    if sys.platform != "win32":
        assert (target.stat().st_mode & 0o777) == 0o600

    atomic_write_text(target, '{"v": 2}\n', fsync=False)
    assert target.read_text(encoding="utf-8") == '{"v": 2}\n'
    assert [p.name for p in target.parent.iterdir()] == ["data.json"]


def test_stream_hasher_enforces_max_bytes_and_computes_hashes() -> None:
    payload = b"retrofetch-stream-payload"
    hasher = StreamHasher(
        need_sha1=True, need_md5=True, need_crc32=True, max_bytes=len(payload)
    )
    hasher.update(payload)
    hashes = hasher.finish()

    assert hasher.bytes_read == len(payload)
    assert hashes == FileHashes(
        sha1=hashlib.sha1(payload).hexdigest(),
        md5=hashlib.md5(payload).hexdigest(),
        crc32=f"{zlib.crc32(payload) & 0xFFFFFFFF:08x}",
    )

    capped = StreamHasher(need_sha1=True, max_bytes=4)
    with pytest.raises(ValueError, match="max_bytes"):
        capped.update(b"12345")


def test_verify_zip_member_rejects_corrupt_traversal_size_mismatch_and_symlink(
    tmp_path: Path,
) -> None:
    payload = b"rom-bytes"
    sha1 = hashlib.sha1(payload).hexdigest()
    expected = Rom(name="Game (USA).rom", size=len(payload), sha1=sha1)

    corrupt = tmp_path / "corrupt.zip"
    corrupt.write_bytes(b"not a zip archive")
    status, reason, _ = verify_zip_member(corrupt, expected)
    assert status == "unverified"
    assert reason == "corrupt or unreadable zip archive"

    traversal = tmp_path / "traversal.zip"
    with zipfile.ZipFile(traversal, "w") as zf:
        zf.writestr("../escape.rom", payload)
    status, reason, _ = verify_zip_member(traversal, expected)
    assert status == "unverified"
    assert reason == "unsafe zip member"

    oversize = tmp_path / "oversize.zip"
    with zipfile.ZipFile(oversize, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("Game (USA).rom", b"A" * 1024)
    status, reason, _ = verify_zip_member(oversize, expected)
    assert status == "failed"
    assert reason is not None and "size mismatch" in reason

    if sys.platform != "win32":
        good = tmp_path / "good.zip"
        with zipfile.ZipFile(good, "w") as zf:
            zf.writestr("Game (USA).rom", payload)
        link = tmp_path / "link.zip"
        link.symlink_to(good)
        status, reason, _ = verify_zip_member(link, expected)
        assert status == "unverified"
        assert reason == "archive is not a regular file"


def test_load_dat_index_evicts_stale_mtime_entries(tmp_path: Path) -> None:
    dat_file = tmp_path / "sample.dat"
    dat_v1 = (
        '<?xml version="1.0"?><datafile>'
        '<game name="Alpha"><rom name="Alpha.rom" size="3" '
        'sha1="a9993e364706816aba3e25717850c26c9cd0d89d"/></game></datafile>'
    )
    dat_v2 = (
        '<?xml version="1.0"?><datafile>'
        '<game name="Beta"><rom name="Beta.rom" size="3" '
        'sha1="0beec7b5ea3f0fdbc95d0dd47f3c5bc275da8a33"/></game></datafile>'
    )
    dat_file.write_text(dat_v1, encoding="utf-8")
    idx1 = load_dat_index(dat_file)
    assert "Alpha" in idx1.roms_by_stem

    dat_file.write_text(dat_v2, encoding="utf-8")
    st = dat_file.stat()
    os.utime(dat_file, ns=(st.st_atime_ns, st.st_mtime_ns + 5_000_000_000))
    idx2 = load_dat_index(dat_file)
    assert "Beta" in idx2.roms_by_stem
    assert "Alpha" not in idx2.roms_by_stem


def test_transfer_context_inheritance_and_hash_stash_avoids_rehash(
    tmp_path: Path,
) -> None:
    stop = threading.Event()
    staging_root = tmp_path / "staging"
    target_dir = tmp_path / "target"
    staging_root.mkdir()
    staged = staging_root / "staged.rom"
    dest = target_dir / "final.rom"
    payload = b"verified-rom-payload"
    staged.write_bytes(payload)
    sha1 = hashlib.sha1(payload).hexdigest()
    expected = Rom(name="final.rom", size=len(payload), sha1=sha1)
    candidate = DownloadCandidate(
        url="https://example.test/final.rom",
        filename="final.rom",
        source="test",
        expected_size=len(payload),
    )

    with transfer_context(stop_event=stop, wanted_hashes=(True, False, False)):
        assert active_stop_event() is stop
        assert active_http_client() is None
        with transfer_context():
            assert active_stop_event() is stop
        stash_transfer_hashes(staged, len(payload), FileHashes(sha1=sha1))
        fin = finalize_staged_candidate(
            staged,
            staging_root=staging_root,
            target_dir=target_dir,
            candidate=candidate,
            label="staged file",
        )
        assert fin.path == dest
        popped = pop_transfer_hashes(dest)
        assert popped is not None
        size, precomputed = popped
        assert size == len(payload)
        assert precomputed.sha1 == sha1
        result = verify_file(dest, expected, precomputed_hashes=precomputed)
        assert result.matched is True


def test_stream_http_download_rejects_truncated_body_and_preserves_part(
    tmp_path: Path,
) -> None:
    calls = 0

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal calls
        if request.method == "HEAD":
            return httpx.Response(
                200,
                headers={"Accept-Ranges": "bytes", "Content-Length": "10"},
            )
        calls += 1
        if calls == 1:
            return httpx.Response(
                200,
                headers={"Content-Length": "10"},
                content=b"1234",
            )
        return httpx.Response(
            206,
            headers={"Content-Range": "bytes 4-9/10", "Content-Length": "6"},
            content=b"567890",
        )

    dest = tmp_path / "game.bin"
    with (
        httpx.Client(transport=httpx.MockTransport(handler)) as client,
        transfer_context(http_client=client),
    ):
        with pytest.raises(SourceUnavailable) as exc_info:
            stream_http_download("https://example.test/game.bin", dest)
        assert exc_info.value.retryable is True
        assert not dest.exists()
        part = dest.with_suffix(".bin.part")
        assert part.exists()
        assert part.read_bytes() == b"1234"

        res = stream_http_download("https://example.test/game.bin", dest)
        assert res.path == dest
        assert dest.read_bytes() == b"1234567890"
        assert not part.exists()


def test_host_rate_limiter_opens_circuit_after_repeated_429() -> None:
    limiter = HostRateLimiter(min_interval_s=0.0)
    url = "https://archive.test/file.zip"
    for _ in range(5):
        limiter.record_status(url, 429)
    with pytest.raises(SourceUnavailable, match="host circuit open"):
        limiter.wait_for_slot(url, source_name="archive")

    limiter.record_status(url, 200)
    limiter.wait_for_slot(url, source_name="archive")


def test_wantlist_cache_returns_defensive_copies(tmp_path: Path) -> None:
    invalidate_all(tmp_path)
    entry = CachedWantlist(
        console="snes",
        titles=["Chrono Trigger (USA)"],
        cached_at=datetime.now(timezone.utc),
        ttl_hours=24,
    )
    save_cached(tmp_path, entry)

    loaded_1 = load_cached(tmp_path, "snes")
    assert loaded_1 is not None
    loaded_1.titles.append("MUTATED")

    loaded_2 = load_cached(tmp_path, "snes")
    assert loaded_2 is not None
    assert loaded_2.titles == ["Chrono Trigger (USA)"]

    invalidate_all(tmp_path)
    assert not any(key[0] == tmp_path.resolve() for key in _MEM_CACHE)


def test_state_quarantines_non_dict_game_items_and_tracks_in_place_mutations(
    tmp_path: Path,
) -> None:
    console_dir = tmp_path / "nes"
    console_dir.mkdir()
    state_file = console_dir / ".retrofetch-state.json"
    state_file.write_text(
        json.dumps({"console": "nes", "games": ["not-a-dict"]}),
        encoding="utf-8",
    )

    loaded = load_state("nes", tmp_path)
    assert loaded.games == []
    corrupt_files = list(console_dir.glob(".retrofetch-state.json.corrupt.*"))
    assert len(corrupt_files) == 1

    state = State(console="nes")
    update_game(state, "Mario", item_id="1", status="acquired")
    update_game(state, "Zelda", item_id="2", status="failed")
    # Replace an entry in place (same list length, different object identity).
    state.games[0] = state.games[1]
    update_game(state, "Zelda", item_id="2", status="acquired")
    assert state.games[0].status == "acquired"


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlinks")
def test_organizer_does_not_clobber_destination_symlink(tmp_path: Path) -> None:
    outside = tmp_path / "outside.bin"
    outside.write_bytes(b"payload")
    target_dir = tmp_path / "roms"
    target_dir.mkdir()
    (target_dir / "Game (USA).bin").symlink_to(outside)

    extracted = tmp_path / "incoming.bin"
    extracted.write_bytes(b"payload")

    result = place_file(extracted, target_dir, "Game (USA).bin")
    assert result.status == "placed"
    assert result.final_path.name == "Game (2) (USA).bin"
    assert (target_dir / "Game (USA).bin").is_symlink()


def test_source_registry_consistency() -> None:
    switch_entry = {"shortname": "switch", "class": "B"}
    assert "romsim" in available_sources(switch_entry, display=False)
    assert "romslab" in available_sources(switch_entry, display=False)
    assert "telegram" in available_sources(switch_entry, display=False)
    assert has_browse_provider(switch_entry) is True
    assert is_torrent_source("minerva_torrent") is True
    assert is_torrent_source("minerva_http") is False
    assert (
        is_authoritative_empty(
            "minerva_http", {"shortname": "nes", "minerva_path": "No-Intro/NES"}
        )
        is True
    )
    assert "romsretro" in SOURCE_SPECS_BY_NAME


def test_romsretro_tags_own_source_name_and_rejects_empty_title(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    source = RomsretroSource({"shortname": "nes", "romsretro_slug": "nes"})
    html = (
        '<a href="https://romsretro.com/roms/nes/super-mario-bros.html">Super Mario Bros</a>'
        '<a href="https://romsretro.com/download/super-mario-bros.zip">Download</a>'
    )
    monkeypatch.setattr(source, "_get", lambda _url: html)
    assert source.find_url_for_game("!!!") is None

    candidate = source.find_url_for_game("Super Mario Bros")
    assert candidate is not None
    assert candidate.source == "romsretro"


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlinks")
def test_bios_source_rejects_symlink_destination(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bios_root = tmp_path / "bios"
    ps1_dir = bios_root / "ps1"
    ps1_dir.mkdir(parents=True)
    outside = tmp_path / "secret.bin"
    outside.write_bytes(b"secret")
    (ps1_dir / "scph5501.bin").symlink_to(outside)

    source = BiosSource()
    catalog = BiosCatalog(
        console="ps1",
        files=[
            BiosFile(
                console="ps1",
                filename="scph5501.bin",
                url="https://example.test/scph5501.bin",
                size=6,
                source="test",
            )
        ],
    )
    monkeypatch.setattr(source, "list_files", lambda _console: catalog)

    with pytest.raises(SourceUnavailable, match="unsafe"):
        source.download("ps1", bios_root)


def test_cli_display_markup_safety_and_report_escaping_and_filter(
    tmp_path: Path,
) -> None:
    buf = io.StringIO()
    cons = Console(file=buf, force_terminal=False, color_system=None)
    on_event = verbose_formatter(cons)
    on_event(
        GameStartEvent(console="snes", game="Zelda [USA] [!]", source="minerva_http")
    )
    on_event(
        GameDoneEvent(
            game="Zelda [USA] [!]",
            source="minerva_http",
            sha1="abcdef123456",
            size=42,
        )
    )
    rendered = buf.getvalue()
    assert "Zelda [USA] [!]" in rendered

    # LiveDownloadDisplay ignores events outside context manager lifecycle.
    display = LiveDownloadDisplay(cons, "snes", 1)
    display.on_event(
        GameStartEvent(
            console="snes", game="BeforeEnter [USA]", source="minerva_http"
        )
    )

    cov = CoverageReport(
        by_console=[
            ConsoleCoverage(
                shortname="snes",
                class_="A",
                target=4,
                acquired=1,
                unverified=0,
                failed=1,
                pending=0,
                status="1/4 acquired, 1 failed, 1 cancelled, 1 skipped",
                skipped_games=1,
                cancelled=1,
            ),
            ConsoleCoverage(
                shortname="nes",
                class_="A",
                target=2,
                acquired=2,
                unverified=0,
                failed=0,
                pending=0,
                status="complete",
                skipped_games=0,
                cancelled=0,
            ),
        ],
        status_totals=Counter(
            {"acquired": 3, "failed": 1, "skipped_games": 1, "cancelled": 1}
        ),
        class_totals=Counter({"A": 2}),
        failed_games=[("snes", "Pipe | `Backtick`\nLine", "bad | `err`\nmsg")],
        timestamp="2026-01-01T00:00:00+00:00",
    )
    filtered = filter_coverage_report(cov, "snes")
    assert filtered.status_totals["skipped_games"] == 1
    assert filtered.status_totals["cancelled"] == 1
    assert filtered.status_totals["acquired"] == 1

    md_out = tmp_path / "coverage.md"
    write_coverage_markdown(filtered, md_out)
    md = md_out.read_text(encoding="utf-8")
    assert r"Pipe | \`Backtick\` Line" in md
    assert r"bad | \`err\` msg" in md

    json_out = tmp_path / "coverage.json"
    text = write_coverage_json(filtered, json_out)
    parsed = json.loads(text)
    assert parsed["status_totals"]["skipped_games"] == 1
    assert json_out.read_text(encoding="utf-8") == text + "\n"


def test_wantlist_filter_and_config_smoke(tmp_path: Path) -> None:
    flt = WantlistFilter()
    include = {"Game A"}
    exclude = {"Game C"}
    persisted = {"Game B": "verified", "Game D": "failed"}

    assert flt.matches_status(
        "Game A", include=include, exclude=exclude, persisted_status=persisted
    )
    flt.toggle_queued_only()
    assert flt.matches_status(
        "Game A", include=include, exclude=exclude, persisted_status=persisted
    )
    assert not flt.matches_status(
        "Game B", include=include, exclude=exclude, persisted_status=persisted
    )

    cfg = Config(roms_root=tmp_path / "roms", bios_root=tmp_path / "bios")
    assert cfg.roms_root == tmp_path / "roms"
