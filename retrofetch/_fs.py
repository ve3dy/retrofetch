"""Filesystem helpers for atomic file writes."""

from __future__ import annotations

import os
import secrets
from pathlib import Path


def atomic_write_text(
    path: Path,
    content: str,
    *,
    fsync: bool = True,
    mode: int | None = None,
) -> os.stat_result:
    """Atomically write UTF-8 text (LF-normalized) to ``path`` and return its stat."""
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.parent / f".{target.name}.{secrets.token_hex(6)}.tmp"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    open_mode = 0o666 if mode is None else mode
    fd = os.open(tmp, flags, open_mode)
    try:
        try:
            fh = os.fdopen(fd, "w", encoding="utf-8", newline="\n")
        except BaseException:
            os.close(fd)
            raise
        with fh:
            fh.write(content)
            fh.flush()
            if mode is not None:
                try:
                    os.chmod(tmp, mode)
                except OSError:
                    pass
            if fsync:
                os.fsync(fh.fileno())
            st = os.fstat(fh.fileno())
        os.replace(tmp, target)
        return st
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
