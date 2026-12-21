"""File organizer with collision handling."""

from __future__ import annotations

import logging
import shutil
from dataclasses import dataclass
from pathlib import Path

from retrofetch.dat import hash_file
from retrofetch.sanitize import (
    REGION_SUFFIX_RE,
    make_long_path,
    sanitize_filename,
)

_log = logging.getLogger(__name__)

__all__ = [
    "PlaceResult",
    "place_file",
    "safe_target_path",
]


@dataclass
class PlaceResult:
    status: str
    final_path: Path
    reason: str | None = None


def safe_target_path(target_dir: Path, canonical_name: str) -> Path:
    target_dir = Path(target_dir)
    safe_name = sanitize_filename(canonical_name, str(target_dir))
    return target_dir / safe_name


def place_file(
    extracted: Path,
    target_dir: Path,
    canonical_name: str,
) -> PlaceResult:
    extracted = Path(extracted)
    target_dir = Path(target_dir)
    target_dir.mkdir(parents=True, exist_ok=True)
    final = safe_target_path(target_dir, canonical_name)
    safe_name = final.name
    final_long = make_long_path(final)
    if final.is_symlink() or final.exists():
        same_content = False
        if not final.is_symlink():
            try:
                if final.stat().st_size == extracted.stat().st_size:
                    existing_sha = hash_file(
                        final, need_sha1=True, need_md5=False, need_crc32=False
                    )[0]
                    incoming_sha = hash_file(
                        extracted, need_sha1=True, need_md5=False, need_crc32=False
                    )[0]
                    same_content = existing_sha == incoming_sha
            except OSError:
                same_content = False
        if same_content:
            try:
                extracted.unlink()
            except OSError:
                pass
            return PlaceResult(status="already_present", final_path=final)
        stem = final.stem
        ext = final.suffix
        region = ""
        match = REGION_SUFFIX_RE.search(stem)
        if match:
            region = match.group(1)
            stem = stem[: match.start()]
        suffix_num = 2
        while True:
            candidate_name = f"{stem} ({suffix_num}){region}{ext}"
            candidate = safe_target_path(target_dir, candidate_name)
            if not candidate.is_symlink() and not candidate.exists():
                final = candidate
                final_long = make_long_path(final)
                break
            suffix_num += 1
        _log.warning(
            "collision with different hash at %s; using %s instead",
            safe_name,
            final.name,
        )
    shutil.move(str(extracted), str(final_long))
    return PlaceResult(status="placed", final_path=final)
