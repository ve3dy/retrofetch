"""Archive extraction via py7zr, rarfile, tarfile, and zipfile."""

from __future__ import annotations

import logging
import re
import stat
import tarfile
import tempfile
import zipfile
from pathlib import Path, PureWindowsPath

from retrofetch.sanitize import sanitize_filename

_log = logging.getLogger(__name__)

_IGNORABLE_SUFFIXES = (".txt", ".nfo", ".md", ".diz", ".sfv", ".ds_store")
_DRIVE_RE = re.compile(r"^[A-Za-z]:")


class ExtractionError(Exception):
    """Raised when archive extraction fails or yields no usable payload."""


def _is_ignorable(name: str) -> bool:
    lc = name.lower()
    if lc.endswith(_IGNORABLE_SUFFIXES):
        return True
    base = Path(lc).name
    return base in {"readme", "license"}


def _validate_member_path(name: str) -> None:
    """Reject path traversal, absolute paths, and Windows drive-letter paths."""
    if not name or "\x00" in name:
        raise ExtractionError(f"unsafe archive member path: {name!r}")
    normalized = name.replace("\\", "/")
    if normalized.startswith("/") or _DRIVE_RE.match(normalized) or PureWindowsPath(name).drive:
        raise ExtractionError(f"unsafe absolute archive member path: {name!r}")
    parts = [part for part in normalized.split("/") if part]
    if any(part == ".." for part in parts):
        raise ExtractionError(f"unsafe traversal archive member path: {name!r}")


def _unique_target(dest: Path, safe_name: str, used: set[Path]) -> Path:
    """Return a non-colliding path in dest so archive members never silently overwrite each other."""
    candidate = dest / safe_name
    if candidate not in used and not candidate.exists():
        used.add(candidate)
        return candidate
    stem = candidate.stem
    suffix = candidate.suffix
    counter = 1
    while True:
        alt = dest / f"{stem}_{counter}{suffix}"
        if alt not in used and not alt.exists():
            used.add(alt)
            return alt
        counter += 1


_TAR_COMPRESSION_SUFFIXES = (".gz", ".bz2", ".xz", ".zst", ".lz", ".lzma")
_TAR_SHORT_SUFFIXES = (".tgz", ".tbz2", ".txz")


def _is_tar_suffixes(suffixes: list[str]) -> bool:
    if not suffixes:
        return False
    if suffixes[-1] == ".tar" or suffixes[-1] in _TAR_SHORT_SUFFIXES:
        return True
    return (
        len(suffixes) >= 2
        and suffixes[-2] == ".tar"
        and suffixes[-1] in _TAR_COMPRESSION_SUFFIXES
    )


def _cleanup_partial(files: list[Path]) -> None:
    for path in files:
        try:
            path.unlink(missing_ok=True)
        except OSError:
            pass


def is_archive(path: Path) -> bool:
    suffixes = [s.lower() for s in path.suffixes]
    if not suffixes:
        return False
    return suffixes[-1] in (".zip", ".7z", ".rar") or _is_tar_suffixes(suffixes)


def _extract_zip(archive: Path, dest: Path) -> list[Path]:
    dest.mkdir(parents=True, exist_ok=True)
    out: list[Path] = []
    used: set[Path] = set()
    try:
        with zipfile.ZipFile(archive) as zf:
            for info in zf.infolist():
                if info.is_dir():
                    continue
                _validate_member_path(info.filename)
                if stat.S_ISLNK(info.external_attr >> 16):
                    raise ExtractionError(f"unsafe symlink in archive: {info.filename}")
                if _is_ignorable(info.filename):
                    continue
                safe_name = sanitize_filename(Path(info.filename).name)
                target = _unique_target(dest, safe_name, used)
                with zf.open(info) as src, open(target, "wb") as dst:
                    while True:
                        chunk = src.read(1024 * 1024)
                        if not chunk:
                            break
                        dst.write(chunk)
                out.append(target)
    except Exception:
        _cleanup_partial(out)
        raise
    return out


def _extract_7z(archive: Path, dest: Path) -> list[Path]:
    try:
        import py7zr
    except ImportError as exc:
        raise ExtractionError(f"py7zr not installed: {exc}") from exc
    dest.mkdir(parents=True, exist_ok=True)
    out: list[Path] = []
    used: set[Path] = set()
    with py7zr.SevenZipFile(archive, mode="r") as sz:
        members = sz.list()
        filtered: list[str] = []
        for info in members:
            name = info.filename
            _validate_member_path(name)
            if getattr(info, "is_symlink", False):
                raise ExtractionError(f"unsafe symlink in archive: {name}")
            if getattr(info, "is_directory", False):
                continue
            if _is_ignorable(name):
                continue
            filtered.append(name)
        if not filtered:
            return out
        with tempfile.TemporaryDirectory(prefix="retrofetch-7z-", dir=dest) as tmp:
            stage = Path(tmp).resolve()
            sz.extract(path=str(stage), targets=filtered)
            try:
                for name in filtered:
                    raw_path = stage / name
                    current = stage
                    for part in raw_path.relative_to(stage).parts:
                        current = current / part
                        if current.is_symlink():
                            raise ExtractionError(
                                f"unsafe symlink extracted from archive: {name}"
                            )
                    src_path = raw_path.resolve()
                    if not src_path.is_relative_to(stage):
                        raise ExtractionError(
                            f"unsafe extracted path escapes staging dir: {name}"
                        )
                    if not src_path.is_file():
                        continue
                    safe_name = sanitize_filename(Path(name).name)
                    target = _unique_target(dest, safe_name, used)
                    src_path.replace(target)
                    out.append(target)
            except Exception:
                _cleanup_partial(out)
                raise
    return out


def _extract_rar(archive: Path, dest: Path) -> list[Path]:
    try:
        import rarfile
    except ImportError as exc:
        raise ExtractionError(f"rarfile not installed: {exc}") from exc
    dest.mkdir(parents=True, exist_ok=True)
    out: list[Path] = []
    used: set[Path] = set()
    try:
        with rarfile.RarFile(archive) as rf:
            for info in rf.infolist():
                if info.is_dir():
                    continue
                _validate_member_path(info.filename)
                if getattr(info, "is_symlink", lambda: False)():
                    raise ExtractionError(f"unsafe symlink in archive: {info.filename}")
                if _is_ignorable(info.filename):
                    continue
                safe_name = sanitize_filename(Path(info.filename).name)
                target = _unique_target(dest, safe_name, used)
                with rf.open(info) as src, open(target, "wb") as dst:
                    while True:
                        chunk = src.read(1024 * 1024)
                        if not chunk:
                            break
                        dst.write(chunk)
                out.append(target)
    except rarfile.Error as exc:
        _cleanup_partial(out)
        raise ExtractionError(f"rar extraction failed: {exc}") from exc
    except Exception:
        _cleanup_partial(out)
        raise
    return out


def _extract_tar(archive: Path, dest: Path) -> list[Path]:
    dest.mkdir(parents=True, exist_ok=True)
    out: list[Path] = []
    used: set[Path] = set()
    try:
        with tarfile.open(archive, mode="r:*") as tf:
            for member in tf.getmembers():
                if member.isdir():
                    continue
                _validate_member_path(member.name)
                if member.issym() or member.islnk():
                    raise ExtractionError(f"unsafe link in archive: {member.name}")
                if not member.isfile():
                    continue
                if _is_ignorable(member.name):
                    continue
                safe_name = sanitize_filename(Path(member.name).name)
                target = _unique_target(dest, safe_name, used)
                src = tf.extractfile(member)
                if src is None:
                    continue
                with src, open(target, "wb") as dst:
                    while True:
                        chunk = src.read(1024 * 1024)
                        if not chunk:
                            break
                        dst.write(chunk)
                out.append(target)
    except Exception:
        _cleanup_partial(out)
        raise
    return out


def extract_archive(archive: Path, dest: Path) -> list[Path]:
    archive = Path(archive)
    dest = Path(dest)
    if not archive.exists():
        raise ExtractionError(f"archive not found: {archive}")
    suffixes = [s.lower() for s in archive.suffixes]
    last = suffixes[-1] if suffixes else ""
    try:
        if last == ".zip":
            files = _extract_zip(archive, dest)
        elif last == ".7z":
            files = _extract_7z(archive, dest)
        elif last == ".rar":
            files = _extract_rar(archive, dest)
        elif _is_tar_suffixes(suffixes):
            files = _extract_tar(archive, dest)
        else:
            raise ExtractionError(f"unsupported archive type: {archive.suffix}")
    except ExtractionError:
        raise
    except Exception as exc:
        raise ExtractionError(f"extraction failed for {archive.name}: {exc}") from exc
    if not files:
        raise ExtractionError(f"archive had no usable payload: {archive.name}")
    return files
