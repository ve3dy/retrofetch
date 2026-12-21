"""DAT parser (Logiqx XML) and hash verifier."""

from __future__ import annotations

import hashlib
import os
import stat
import threading
import zipfile
import zlib
from collections import OrderedDict
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath
from typing import Protocol
from xml.etree import ElementTree as ET

from retrofetch.catalog import strip_disc_marker

_DAT_INDEX_CACHE_MAX = 32
_dat_index_lock = threading.Lock()
_dat_path_locks: dict[Path, threading.Lock] = {}
_dat_index_cache: OrderedDict[tuple[Path, int, int], DatIndex] = OrderedDict()


class _ReadableStream(Protocol):
    def read(self, size: int = -1, /) -> bytes: ...


@dataclass
class Rom:
    name: str
    size: int
    crc32: str | None = None
    md5: str | None = None
    sha1: str | None = None


@dataclass
class GameEntry:
    name: str
    description: str
    category: str | None
    roms: list[Rom] = field(default_factory=list)


@dataclass
class DatEntry:
    games: list[GameEntry] = field(default_factory=list)


@dataclass(frozen=True)
class FileHashes:
    sha1: str = ""
    md5: str = ""
    crc32: str = ""

    def matches_requirements(self, expected: Rom) -> bool:
        return (
            (not expected.sha1 or bool(self.sha1))
            and (not expected.md5 or bool(self.md5))
            and (not expected.crc32 or bool(self.crc32))
        )

    @property
    def is_empty(self) -> bool:
        return not (self.sha1 or self.md5 or self.crc32)


class StreamHasher:
    def __init__(
        self,
        *,
        need_sha1: bool = True,
        need_md5: bool = True,
        need_crc32: bool = True,
        max_bytes: int | None = None,
    ) -> None:
        self._sha1 = hashlib.sha1(usedforsecurity=False) if need_sha1 else None
        self._md5 = hashlib.md5(usedforsecurity=False) if need_md5 else None
        self._need_crc32 = need_crc32
        self._crc = 0
        self._bytes_read = 0
        self._max_bytes = max_bytes

    @property
    def bytes_read(self) -> int:
        return self._bytes_read

    def update(self, chunk: bytes) -> None:
        if not chunk:
            return
        self._bytes_read += len(chunk)
        if self._max_bytes is not None and self._bytes_read > self._max_bytes:
            raise ValueError("stream exceeded max_bytes")
        if self._sha1 is not None:
            self._sha1.update(chunk)
        if self._md5 is not None:
            self._md5.update(chunk)
        if self._need_crc32:
            self._crc = zlib.crc32(chunk, self._crc)

    def finish(self) -> FileHashes:
        return FileHashes(
            sha1=self._sha1.hexdigest() if self._sha1 is not None else "",
            md5=self._md5.hexdigest() if self._md5 is not None else "",
            crc32=f"{self._crc & 0xFFFFFFFF:08x}" if self._need_crc32 else "",
        )


@dataclass
class VerifyResult:
    matched: bool
    reason: str | None
    computed_sha1: str
    computed_crc32: str
    computed_md5: str


@dataclass
class DatIndex:
    dat: DatEntry
    games_by_base_title: dict[str, GameEntry]
    roms_by_name: dict[str, Rom]
    roms_by_stem: dict[str, Rom]


def parse_dat(dat_path: Path) -> DatEntry:
    games: list[GameEntry] = []
    root: ET.Element | None = None
    for event, elem in ET.iterparse(str(dat_path), events=("start", "end")):
        if event == "start":
            if root is None:
                root = elem
            continue
        if elem.tag == "game":
            roms: list[Rom] = []
            for rom_el in elem.findall("rom"):
                size_raw = rom_el.get("size", "0")
                try:
                    size = int(size_raw)
                except ValueError:
                    size = 0
                crc_raw = rom_el.get("crc")
                md5_raw = rom_el.get("md5")
                sha1_raw = rom_el.get("sha1")
                roms.append(
                    Rom(
                        name=rom_el.get("name", ""),
                        size=size,
                        crc32=crc_raw.lower() if crc_raw else None,
                        md5=md5_raw.lower() if md5_raw else None,
                        sha1=sha1_raw.lower() if sha1_raw else None,
                    )
                )
            desc_el = elem.find("description")
            description = (
                desc_el.text
                if desc_el is not None and desc_el.text
                else elem.get("name", "")
            )
            games.append(
                GameEntry(
                    name=elem.get("name", ""),
                    description=description,
                    category=elem.get("category"),
                    roms=roms,
                )
            )
            elem.clear()
            if root is not None:
                root.clear()
    return DatEntry(games=games)


def load_dat_index(dat_path: Path) -> DatIndex:
    resolved = Path(dat_path).resolve()
    st = resolved.stat()
    key = (resolved, st.st_mtime_ns, st.st_size)
    with _dat_index_lock:
        cached = _dat_index_cache.get(key)
        if cached is not None:
            _dat_index_cache.move_to_end(key)
            return cached
        path_lock = _dat_path_locks.setdefault(resolved, threading.Lock())

    with path_lock:
        st = resolved.stat()
        key = (resolved, st.st_mtime_ns, st.st_size)
        with _dat_index_lock:
            cached = _dat_index_cache.get(key)
            if cached is not None:
                _dat_index_cache.move_to_end(key)
                return cached

        dat = parse_dat(resolved)
        games_by_base_title: dict[str, GameEntry] = {}
        roms_by_name: dict[str, Rom] = {}
        roms_by_stem: dict[str, Rom] = {}
        for game in dat.games:
            games_by_base_title.setdefault(strip_disc_marker(game.name).lower(), game)
            for rom in game.roms:
                roms_by_name[rom.name] = rom
                roms_by_stem.setdefault(Path(rom.name).stem, rom)
        index = DatIndex(
            dat=dat,
            games_by_base_title=games_by_base_title,
            roms_by_name=roms_by_name,
            roms_by_stem=roms_by_stem,
        )
        with _dat_index_lock:
            for stale_key in [k for k in _dat_index_cache if k[0] == resolved]:
                _dat_index_cache.pop(stale_key, None)
            _dat_index_cache[key] = index
            _dat_index_cache.move_to_end(key)
            while len(_dat_index_cache) > _DAT_INDEX_CACHE_MAX:
                _dat_index_cache.popitem(last=False)
        return index


def hash_stream(
    stream: _ReadableStream,
    *,
    need_sha1: bool = True,
    need_md5: bool = True,
    need_crc32: bool = True,
) -> tuple[str, str, str]:
    if not (need_sha1 or need_md5 or need_crc32):
        return "", "", ""
    hasher = StreamHasher(
        need_sha1=need_sha1,
        need_md5=need_md5,
        need_crc32=need_crc32,
    )
    while True:
        chunk = stream.read(1024 * 1024)
        if not chunk:
            break
        hasher.update(chunk)
    hashes = hasher.finish()
    return (hashes.sha1, hashes.md5, hashes.crc32)


def hash_file(
    file: Path,
    *,
    need_sha1: bool = True,
    need_md5: bool = True,
    need_crc32: bool = True,
) -> tuple[str, str, str]:
    if not (need_sha1 or need_md5 or need_crc32):
        return "", "", ""
    with open(file, "rb") as f:
        return hash_stream(
            f,
            need_sha1=need_sha1,
            need_md5=need_md5,
            need_crc32=need_crc32,
        )


def verify_hashes(
    size: int,
    expected: Rom,
    *,
    sha1: str = "",
    md5: str = "",
    crc32: str = "",
) -> VerifyResult:
    if expected.size and size != expected.size:
        return VerifyResult(
            False,
            f"size mismatch: expected {expected.size}, got {size}",
            "",
            "",
            "",
        )
    if expected.sha1 and sha1.lower() != expected.sha1.lower():
        return VerifyResult(
            False,
            f"sha1 mismatch: expected {expected.sha1}, got {sha1}",
            sha1,
            crc32,
            md5,
        )
    if expected.crc32 and crc32.lower() != expected.crc32.lower():
        return VerifyResult(
            False,
            f"crc32 mismatch: expected {expected.crc32}, got {crc32}",
            sha1,
            crc32,
            md5,
        )
    if expected.md5 and md5.lower() != expected.md5.lower():
        return VerifyResult(
            False,
            f"md5 mismatch: expected {expected.md5}, got {md5}",
            sha1,
            crc32,
            md5,
        )
    return VerifyResult(True, None, sha1, crc32, md5)


def verify_file(
    file: Path,
    expected: Rom,
    *,
    precomputed_hashes: FileHashes | tuple[str, str, str] | None = None,
) -> VerifyResult:
    try:
        actual_size = file.stat().st_size
    except FileNotFoundError:
        return VerifyResult(False, f"file not found: {file}", "", "", "")
    if expected.size and actual_size != expected.size:
        return verify_hashes(actual_size, expected)
    hashes: FileHashes | None
    if isinstance(precomputed_hashes, FileHashes):
        hashes = precomputed_hashes
    elif precomputed_hashes is not None:
        hashes = FileHashes(*precomputed_hashes)
    else:
        hashes = None
    if hashes is None or not hashes.matches_requirements(expected):
        sha1_hex, md5_hex, crc_hex = hash_file(
            file,
            need_sha1=bool(expected.sha1),
            need_md5=bool(expected.md5),
            need_crc32=bool(expected.crc32),
        )
        hashes = FileHashes(sha1=sha1_hex, md5=md5_hex, crc32=crc_hex)
    return verify_hashes(
        actual_size,
        expected,
        sha1=hashes.sha1,
        md5=hashes.md5,
        crc32=hashes.crc32,
    )


def _is_unsafe_zip_member(info: zipfile.ZipInfo) -> bool:
    if stat.S_ISLNK(info.external_attr >> 16):
        return True
    normalized = info.filename.replace("\\", "/")
    if normalized.startswith("/") or (len(normalized) >= 2 and normalized[1] == ":"):
        return True
    return ".." in PurePosixPath(normalized).parts


def verify_zip_member(
    archive_path: Path, expected: Rom
) -> tuple[str, str | None, VerifyResult | None]:
    try:
        st = os.lstat(archive_path)
    except OSError:
        return ("unverified", "corrupt or unreadable zip archive", None)
    if not stat.S_ISREG(st.st_mode):
        return ("unverified", "archive is not a regular file", None)
    try:
        with zipfile.ZipFile(archive_path) as zf:
            candidates = [info for info in zf.infolist() if not info.is_dir()]
            exact = [
                info for info in candidates if Path(info.filename).name == expected.name
            ]
            if exact:
                info = exact[0]
            elif len(candidates) == 1:
                info = candidates[0]
            else:
                return ("unverified", "zip member not found", None)
            if _is_unsafe_zip_member(info):
                return ("unverified", "unsafe zip member", None)
            if expected.size and info.file_size != expected.size:
                result = VerifyResult(
                    False,
                    f"zip member size mismatch: expected {expected.size}, got {info.file_size}",
                    "",
                    "",
                    "",
                )
                return ("failed", result.reason, result)
            hasher = StreamHasher(
                need_sha1=bool(expected.sha1),
                need_md5=bool(expected.md5),
                need_crc32=bool(expected.crc32),
                max_bytes=expected.size if expected.size > 0 else None,
            )
            try:
                with zf.open(info) as fh:
                    while True:
                        chunk = fh.read(1024 * 1024)
                        if not chunk:
                            break
                        hasher.update(chunk)
            except ValueError:
                result = VerifyResult(
                    False,
                    f"zip member size mismatch: expected {expected.size}, got >{expected.size}",
                    "",
                    "",
                    "",
                )
                return ("failed", result.reason, result)
            hashes = hasher.finish()
            result = verify_hashes(
                hasher.bytes_read,
                expected,
                sha1=hashes.sha1,
                md5=hashes.md5,
                crc32=hashes.crc32,
            )
            if result.matched:
                return ("verified", None, result)
            return ("failed", result.reason or "hash mismatch", result)
    except (OSError, zipfile.BadZipFile, RuntimeError, zlib.error, EOFError):
        return ("unverified", "corrupt or unreadable zip archive", None)
