from __future__ import annotations

import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx

from retrofetch.downloader import stream_http_download
from retrofetch.events import EventBus
from retrofetch.http import active_stop_event
from retrofetch.sources import DownloadCancelled, SourceUnavailable
from retrofetch.sources._http_helpers import (
    PooledHttpMixin,
    coerce_size,
    quote_archive_filename,
    quote_archive_identifier,
    safe_dest_path,
)
from retrofetch.sources.minerva_http import MinervaHttpSource


@dataclass(frozen=True)
class BiosFile:
    console: str
    filename: str
    url: str
    size: int | None
    source: str


@dataclass(frozen=True)
class BiosCatalog:
    console: str
    files: list[BiosFile]


_MINERVA_BIOS_PATHS: dict[str, str] = {
    "psx": "Redump/Sony - PlayStation - BIOS Images",
    "ps2": "Redump/Sony - PlayStation 2 - BIOS Images",
    "saturn": "Redump/Sega - Saturn - BIOS Images",
    "segacd": "Redump/Sega - Mega CD & Sega CD - BIOS Images",
    "megacd": "Redump/Sega - Mega CD & Sega CD - BIOS Images",
    "dreamcast": "Redump/Sega - Dreamcast - BIOS Images",
    "3do": "Redump/Panasonic - 3DO Interactive Multiplayer - BIOS Images",
    "pcenginecd": "Redump/NEC - PC Engine CD & TurboGrafx CD - BIOS Images",
    "tg-cd": "Redump/NEC - PC Engine CD & TurboGrafx CD - BIOS Images",
    "neogeocd": "Redump/SNK - Neo Geo CD - BIOS Images",
    "gc": "Redump/Nintendo - GameCube - BIOS Images",
}

_LIBRETRO_IDENTIFIER = "retroarch-system-bios-pack"
_BIOS_EXTENSIONS = (".bin", ".rom", ".pce", ".zip", ".7z", ".iso")
_LIBRETRO_FILE_MAP: dict[str, tuple[str, ...]] = {
    "psx": ("scph5500.bin", "scph5501.bin", "scph5502.bin", "scph1001.bin"),
    "ps2": ("scph39001.bin", "scph10000.bin", "scph70000.bin"),
    "saturn": ("saturn_bios.bin", "mpr-17933.bin", "sega_101.bin"),
    "segacd": ("bios_CD_U.bin", "bios_CD_E.bin", "bios_CD_J.bin"),
    "megacd": ("bios_CD_U.bin", "bios_CD_E.bin", "bios_CD_J.bin"),
    "dreamcast": ("dc_boot.bin", "dc_flash.bin"),
    "3do": ("panafz10.bin", "panafz10-norsa.bin", "panafz1.bin", "goldstar.bin"),
    "pcenginecd": ("syscard3.pce",),
    "tg-cd": ("syscard3.pce",),
    "neogeocd": ("neocd.bin", "uni-bioscd.rom"),
    "gc": ("IPL.bin", "ipl.bin"),
}


class BiosSource(PooledHttpMixin):
    def __init__(
        self,
        *,
        minerva_base_url: str = "https://minerva-archive.org/browse/",
        archive_identifier: str = _LIBRETRO_IDENTIFIER,
        archive_metadata_base_url: str = "https://archive.org/metadata/",
        archive_download_base_url: str = "https://archive.org/download/",
        timeout: float = 30.0,
    ) -> None:
        self._init_http_pool()
        self.minerva_base_url = minerva_base_url
        self.archive_identifier = archive_identifier
        self.archive_metadata_base_url = archive_metadata_base_url.rstrip("/") + "/"
        self.archive_download_base_url = archive_download_base_url.rstrip("/") + "/"
        self.timeout = timeout
        self._catalog_cache: dict[str, BiosCatalog] = {}
        self._catalog_lock = threading.Lock()

    @staticmethod
    def supported_consoles() -> list[str]:
        return sorted(set(_MINERVA_BIOS_PATHS) | set(_LIBRETRO_FILE_MAP))

    @staticmethod
    def _coerce_size(value: Any) -> int | None:
        return coerce_size(value)

    @staticmethod
    def _quote_identifier(identifier: str) -> str:
        return quote_archive_identifier(identifier)

    @staticmethod
    def _quote_filename(filename: str) -> str:
        return quote_archive_filename(filename)

    def _archive_url(self, filename: str) -> str:
        return (
            self.archive_download_base_url
            + self._quote_identifier(self.archive_identifier)
            + "/"
            + self._quote_filename(filename)
        )

    def _minerva_files(self, console: str) -> list[BiosFile]:
        path = _MINERVA_BIOS_PATHS.get(console)
        if path is None:
            return []
        source = MinervaHttpSource(
            {"minerva_path": path, "extensions": list(_BIOS_EXTENSIONS)},
            base_url=self.minerva_base_url,
            timeout=self.timeout,
        )
        try:
            catalog_files = source.list_catalog_files()
        except DownloadCancelled:
            raise
        except SourceUnavailable:
            return []
        finally:
            source.close()
        return [
            BiosFile(
                console=console,
                filename=file.filename,
                url=file.url,
                size=file.size,
                source="minerva_http",
            )
            for file in catalog_files
        ]

    def _archive_files(self, console: str) -> list[BiosFile]:
        wanted = {name.casefold() for name in _LIBRETRO_FILE_MAP.get(console, ())}
        if not wanted:
            return []
        metadata_url = self.archive_metadata_base_url + self._quote_identifier(
            self.archive_identifier
        )
        try:
            with self._borrow_client(httpx_module=httpx) as client:
                resp = client.get(metadata_url)
        except httpx.HTTPError as exc:
            raise SourceUnavailable(
                f"libretro BIOS metadata unreachable ({type(exc).__name__})"
            ) from exc
        if resp.status_code == 404:
            return []
        if resp.status_code != 200:
            raise SourceUnavailable(
                f"libretro BIOS metadata HTTP {resp.status_code}",
                retryable=resp.status_code in (408, 429) or resp.status_code >= 500,
            )
        try:
            payload = resp.json()
        except ValueError as exc:
            raise SourceUnavailable(
                "libretro BIOS metadata returned invalid JSON", retryable=False
            ) from exc
        raw_files = payload.get("files", []) if isinstance(payload, dict) else []
        files: list[BiosFile] = []
        for raw in raw_files:
            if not isinstance(raw, dict):
                continue
            name = raw.get("name")
            if not isinstance(name, str):
                continue
            if Path(name).name.casefold() not in wanted:
                continue
            files.append(
                BiosFile(
                    console=console,
                    filename=Path(name).name,
                    url=self._archive_url(name),
                    size=self._coerce_size(raw.get("size")),
                    source="archive_org",
                )
            )
        return files

    def list_files(self, console: str) -> BiosCatalog:
        key = console.casefold()
        if key not in self.supported_consoles():
            raise SourceUnavailable(f"no BIOS source configured for console: {console}")
        with self._catalog_lock:
            cached = self._catalog_cache.get(key)
            if cached is not None:
                return cached
        files = self._minerva_files(key)
        if not files:
            files = self._archive_files(key)
        files.sort(key=lambda item: (item.size is None, item.size or 0, item.filename))
        catalog = BiosCatalog(console=key, files=files)
        with self._catalog_lock:
            self._catalog_cache[key] = catalog
        return catalog

    def download(
        self,
        console: str,
        bios_root: Path,
        *,
        limit: int | None = None,
        event_bus: EventBus | None = None,
    ) -> list[Path]:
        catalog = self.list_files(console)
        files = catalog.files
        if limit is not None and limit > 0:
            files = files[:limit]
        root = Path(bios_root)
        target_dir = root / catalog.console
        if not target_dir.resolve(strict=False).is_relative_to(
            root.resolve(strict=False)
        ):
            raise SourceUnavailable(
                "BIOS destination escapes configured root", retryable=False
            )
        if target_dir.is_symlink() or (target_dir.exists() and not target_dir.is_dir()):
            raise SourceUnavailable(
                "BIOS destination directory is not a regular directory",
                retryable=False,
            )
        target_dir.mkdir(parents=True, exist_ok=True)
        paths: list[Path] = []
        stop = active_stop_event()
        for bios_file in files:
            if stop is not None and stop.is_set():
                raise DownloadCancelled("download cancelled")
            final = safe_dest_path(
                target_dir, bios_file.filename, source_name=bios_file.source
            )
            if final.is_symlink() or (final.exists() and not final.is_file()):
                raise SourceUnavailable(
                    f"{bios_file.source} refusing non-regular BIOS destination",
                    retryable=False,
                )
            if final.is_file():
                paths.append(final)
                continue
            result = stream_http_download(
                bios_file.url,
                final,
                event_bus=event_bus,
                event_game=bios_file.filename,
                timeout=self.timeout,
                source_name=bios_file.source,
                expected_size=bios_file.size,
            )
            paths.append(result.path)
        return paths
