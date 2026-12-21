from __future__ import annotations

import io
import tarfile
import types
import zipfile
from pathlib import Path
from unittest import mock

import pytest

from retrofetch.extractor import (
    ExtractionError,
    _extract_rar,
    extract_archive,
    is_archive,
)
from retrofetch.sources import SourceUnavailable
from retrofetch.sources.coolrom import CoolROMSource


def test_zip_flattens_and_avoids_basename_collision(tmp_path: Path) -> None:
    archive = tmp_path / "pack.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("a/game.bin", b"first")
        zf.writestr("b/game.bin", b"second")
        zf.writestr("readme.txt", b"ignored")

    out_dir = tmp_path / "out"
    files = extract_archive(archive, out_dir)

    assert len(files) == 2
    assert {f.name for f in files} == {"game.bin", "game_1.bin"}
    assert {f.read_bytes() for f in files} == {b"first", b"second"}


def test_zip_rejects_path_traversal(tmp_path: Path) -> None:
    archive = tmp_path / "slip.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("../escape.bin", b"evil")

    with pytest.raises(ExtractionError, match="unsafe"):
        extract_archive(archive, tmp_path / "out")
    assert not (tmp_path / "escape.bin").exists()


def test_7z_extracts_cleanly_and_removes_empty_subdirs(tmp_path: Path) -> None:
    py7zr = pytest.importorskip("py7zr")
    src = tmp_path / "src" / "nested" / "sub"
    src.mkdir(parents=True)
    (src / "rom.sfc").write_bytes(b"snes-rom")
    (src / "info.nfo").write_bytes(b"ignored")

    archive = tmp_path / "game.7z"
    with py7zr.SevenZipFile(archive, "w") as sz:
        sz.writeall(tmp_path / "src", arcname="rootdir")

    out_dir = tmp_path / "out"
    files = extract_archive(archive, out_dir)

    assert [f.name for f in files] == ["rom.sfc"]
    assert (out_dir / "rom.sfc").read_bytes() == b"snes-rom"
    assert [p.name for p in out_dir.iterdir()] == ["rom.sfc"]


def test_7z_rejects_traversal_and_symlinks(tmp_path: Path) -> None:
    pytest.importorskip("py7zr")
    archive = tmp_path / "evil.7z"
    archive.write_bytes(b"placeholder")

    for bad_info in (
        types.SimpleNamespace(filename="../escape.bin", is_directory=False, is_symlink=False),
        types.SimpleNamespace(filename="/etc/passwd", is_directory=False, is_symlink=False),
        types.SimpleNamespace(filename="C:\\evil.bin", is_directory=False, is_symlink=False),
        types.SimpleNamespace(filename="link.bin", is_directory=False, is_symlink=True),
    ):
        fake_sz = mock.MagicMock()
        fake_sz.__enter__.return_value = fake_sz
        fake_sz.list.return_value = [bad_info]
        with mock.patch("py7zr.SevenZipFile", return_value=fake_sz):
            with pytest.raises(ExtractionError, match="unsafe"):
                extract_archive(archive, tmp_path / "out")
            fake_sz.extract.assert_not_called()


def test_tar_gz_supported_and_blocks_traversal(tmp_path: Path) -> None:
    archive = tmp_path / "game.tar.gz"
    assert is_archive(archive)
    with tarfile.open(archive, "w:gz") as tf:
        data = b"tar-rom"
        info = tarfile.TarInfo("sub/game.gba")
        info.size = len(data)
        tf.addfile(info, io.BytesIO(data))

    out_dir = tmp_path / "out"
    files = extract_archive(archive, out_dir)
    assert [f.name for f in files] == ["game.gba"]
    assert files[0].read_bytes() == b"tar-rom"

    bad_tar = tmp_path / "evil.tar.gz"
    with tarfile.open(bad_tar, "w:gz") as tf:
        info = tarfile.TarInfo("../escape.gba")
        info.size = 4
        tf.addfile(info, io.BytesIO(b"evil"))

    with pytest.raises(ExtractionError, match="unsafe"):
        extract_archive(bad_tar, tmp_path / "out2")
    assert not (tmp_path / "escape.gba").exists()


def test_rar_creates_dest_directory(tmp_path: Path) -> None:
    archive = tmp_path / "game.rar"
    archive.write_bytes(b"placeholder")
    dest = tmp_path / "missing" / "nested"

    fake_info = types.SimpleNamespace(filename="game.nes", is_dir=lambda: False)
    fake_rf = mock.MagicMock()
    fake_rf.__enter__.return_value = fake_rf
    fake_rf.infolist.return_value = [fake_info]
    fake_rf.open.return_value = io.BytesIO(b"nes-rom")

    fake_rarfile = types.SimpleNamespace(RarFile=lambda _: fake_rf, Error=Exception)
    with mock.patch.dict("sys.modules", {"rarfile": fake_rarfile}):
        files = _extract_rar(archive, dest)

    assert [f.name for f in files] == ["game.nes"]
    assert (dest / "game.nes").read_bytes() == b"nes-rom"


def test_coolrom_redirect_only_treats_removed_php_as_missing() -> None:
    src = CoolROMSource({"coolrom_slug": "snes", "extensions": [".sfc"]})

    removed_resp = types.SimpleNamespace(status_code=302, headers={"Location": "/removed.php"}, text="")
    other_resp = types.SimpleNamespace(status_code=302, headers={"Location": "/maintenance.php"}, text="")

    scraper = mock.MagicMock()
    scraper.get.return_value = removed_resp
    src._scraper = scraper
    assert src._get("/roms/snes/", allow_missing=True) is None

    scraper.get.return_value = other_resp
    with pytest.raises(SourceUnavailable, match="redirect"):
        src._get("/roms/snes/", allow_missing=True)


def test_is_archive_rejects_non_tar_compound_suffix(tmp_path: Path) -> None:
    assert not is_archive(tmp_path / "game.tar.nes")
    assert is_archive(tmp_path / "game.tgz")
    assert is_archive(tmp_path / "game.tar.xz")


def test_zip_failure_cleans_up_partial_extractions(tmp_path: Path) -> None:
    archive = tmp_path / "partial.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("good.bin", b"ok")
        zf.writestr("../escape.bin", b"evil")

    out_dir = tmp_path / "out"
    with pytest.raises(ExtractionError, match="unsafe"):
        extract_archive(archive, out_dir)
    assert not (out_dir / "good.bin").exists()
