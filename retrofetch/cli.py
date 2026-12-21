from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path
from typing import Annotated, Any

import typer
from rich.table import Table

from retrofetch import __version__, _resources
from retrofetch.cli_display import LiveDownloadDisplay, verbose_formatter
from retrofetch.config import (
    Config,
    ConfigError,
    ConsoleOverride,
    default_library_root,
    is_supported_class,
    load_config,
    load_consoles,
    load_overrides,
    resolve_config_path,
    resolve_data_path,
)
from retrofetch.coverage import compute_coverage, filter_coverage_report
from retrofetch.dat import load_dat_index, verify_file, verify_zip_member
from retrofetch.dat_fetch import bootstrap_dats, find_dat_for_console
from retrofetch.events import EventBus
from retrofetch.handheld import app as handheld_app
from retrofetch.logging_setup import setup_logging
from retrofetch.orchestrator import RunReport, run_console
from retrofetch.ranker import resolve_download_set
from retrofetch.report import (
    generate_coverage_report,
    write_coverage_json,
    write_coverage_markdown,
)
from retrofetch.signals import ShutdownCoordinator, install_signal_handlers
from retrofetch.sources import SourceUnavailable
from retrofetch.sources.bios import BiosSource
from retrofetch.sources.registry import available_sources
from retrofetch.state import load_state, save_state, update_game
from retrofetch.ui import console
from retrofetch.wantlist_cache import get_or_fetch_wantlist, load_cached

app = typer.Typer(name="retrofetch", add_completion=False)
app.add_typer(handheld_app, name="handheld")


def _version_callback(value: bool) -> None:
    if value:
        typer.echo(f"retrofetch {__version__}")
        raise typer.Exit(0)


@app.callback(invoke_without_command=True)
def main(
    ctx: typer.Context,
    version: Annotated[
        bool,
        typer.Option(
            "--version",
            callback=_version_callback,
            is_eager=True,
            help="Show version",
        ),
    ] = False,
) -> None:
    if ctx.invoked_subcommand is None and not version:
        typer.echo(ctx.get_help())
        raise typer.Exit(0)


def _load_consoles_or_exit(
    consoles_path: Path | None = None,
) -> tuple[Path, dict[str, Any]]:
    path = consoles_path if consoles_path is not None else resolve_data_path("consoles.yml")
    try:
        return path, load_consoles(path)
    except ConfigError as exc:
        console.print(f"[red]{exc}[/red]")
        raise typer.Exit(2) from exc


def _resolve_config(config_path: Path | None) -> tuple[Path, Config]:
    resolved = resolve_config_path(config_path)
    try:
        return resolved, load_config(resolved)
    except ConfigError as exc:
        console.print(f"[red]Config error:[/red] {exc}")
        raise typer.Exit(2) from exc


def _resolve_console_entry(
    consoles_yml: dict[str, Any], shortname: str
) -> dict[str, Any] | None:
    entries: list[dict[str, Any]] = consoles_yml.get("consoles", []) or []
    for entry in entries:
        if entry.get("shortname") == shortname:
            return entry
    return None


def _select_console_entries(
    consoles_yml: dict[str, Any], console_name: str | None
) -> list[dict[str, Any]]:
    if console_name:
        entry = _resolve_console_entry(consoles_yml, console_name)
        if entry is None:
            console.print(f"[red]Unknown console: {console_name}[/red]")
            raise typer.Exit(2)
        return [entry]
    return list(consoles_yml.get("consoles", []) or [])


def _load_optional_config(config_path: Path | None) -> Config | None:
    if config_path is not None:
        _, cfg = _resolve_config(config_path)
        return cfg
    default_cfg_path = resolve_config_path(None)
    if default_cfg_path.exists():
        try:
            return load_config(default_cfg_path)
        except ConfigError:
            return None
    return None


def _build_consoles_table(
    entries: list[dict[str, Any]], cfg: Config | None
) -> Table:
    table = Table(title="Configured Consoles")
    table.add_column("Shortname", style="cyan", no_wrap=True)
    table.add_column("Name")
    table.add_column("Class", justify="center", no_wrap=True)
    table.add_column("Sources")
    if cfg is not None:
        table.add_column("Cached", justify="right", no_wrap=True)
        table.add_column("Downloaded", justify="right", no_wrap=True)

    for entry in entries:
        short = str(entry.get("shortname", "?"))
        name = str(entry.get("display_name") or short)
        klass = str(entry.get("class", "?"))
        sources_list = available_sources(entry, display=False)
        sources_str = ", ".join(sources_list) if sources_list else "-"

        row = [short, name, klass, sources_str]
        if cfg is not None:
            cached_hit = load_cached(Path(cfg.cache_dir), short)
            cached_str = (
                str(len(cached_hit.titles)) if cached_hit is not None else "-"
            )
            state = load_state(short, cfg.roms_root)
            acquired_count = sum(
                1
                for g in state.games
                if g.outcome == "acquired"
                or g.status in {"acquired", "unverified"}
            )
            downloaded_str = str(acquired_count) if state.games else "-"
            row.extend([cached_str, downloaded_str])
        table.add_row(*row)
    return table


def _resolve_console_limit(
    limit: int | None,
    override: ConsoleOverride | None,
    default_limit: int,
) -> int:
    if limit is not None:
        return limit
    if override is not None and override.limit is not None:
        return override.limit
    return default_limit


def _run_console_download(
    *,
    entry: dict[str, Any],
    short: str,
    wantlist: list[str],
    config: Config,
    consoles_yml: dict[str, Any],
    coordinator: ShutdownCoordinator,
    no_torrent: bool,
    use_live: bool,
    verbose: bool,
) -> RunReport:
    if use_live and wantlist:
        bus = EventBus()
        with LiveDownloadDisplay(console, short, len(wantlist)) as live_display:
            handle = bus.subscribe(live_display.on_event)
            try:
                return run_console(
                    console_entry=entry,
                    wantlist=wantlist,
                    config=config,
                    allow_torrent=not no_torrent,
                    consoles_yml=consoles_yml,
                    stop_event=coordinator.stop_event,
                    event_bus=bus,
                    dry_run=config.dry_run,
                )
            finally:
                bus.unsubscribe(handle)

    bus = EventBus() if verbose else None
    if bus is not None:
        bus.subscribe(verbose_formatter(console))
    return run_console(
        console_entry=entry,
        wantlist=wantlist,
        config=config,
        allow_torrent=not no_torrent,
        consoles_yml=consoles_yml,
        stop_event=coordinator.stop_event,
        event_bus=bus,
        dry_run=config.dry_run,
    )


def _verify_console_dir(
    entry: dict[str, Any],
    consoles_yml: dict[str, Any],
    config: Config,
    dats_dir: Path,
) -> None:
    short = str(entry.get("shortname", "?"))
    if not is_supported_class(str(entry.get("class", ""))):
        return
    target_dir = Path(config.roms_root) / short
    if not target_dir.exists():
        return
    dat_path = find_dat_for_console(short, consoles_yml, dats_dir)
    if dat_path is None:
        console.print(f"[dim]{short}: no DAT available, skipping verify[/dim]")
        return
    dat_index = load_dat_index(dat_path)
    index = dat_index.roms_by_name
    by_stem = dat_index.roms_by_stem
    state = load_state(short, config.roms_root)
    existing_by_filename = {
        game.filename: game for game in state.games if game.filename
    }
    verified = 0
    mismatched = 0
    for file in target_dir.iterdir():
        if file.name.startswith(".") or file.is_symlink() or not file.is_file():
            continue
        rom = index.get(file.name)
        if rom is None and file.suffix.lower() == ".zip":
            rom = by_stem.get(file.stem)
        if rom is None or not (rom.sha1 or rom.crc32 or rom.md5):
            continue
        try:
            file_size = file.stat().st_size
        except OSError:
            continue
        if file.suffix.lower() == ".zip" and file.name != rom.name:
            _, _, result = verify_zip_member(file, rom)
        else:
            result = verify_file(file, rom)
        if result is None:
            continue
        existing = existing_by_filename.get(file.name)
        entry_title = existing.title if existing is not None else rom.name
        extra_id = (
            {"item_id": existing.item_id}
            if existing is not None and existing.item_id is not None
            else {}
        )
        if result.matched:
            verified += 1
            update_game(
                state,
                entry_title,
                status="acquired",
                filename=file.name,
                sha1=result.computed_sha1 or rom.sha1,
                crc32=result.computed_crc32 or rom.crc32,
                size_bytes=file_size,
                phase="terminal",
                outcome="acquired",
                verification="verified",
                **extra_id,
            )
        else:
            mismatched += 1
            update_game(
                state,
                entry_title,
                status="unverified",
                filename=file.name,
                size_bytes=file_size,
                phase="terminal",
                outcome="acquired",
                verification="unverified",
                **extra_id,
            )
    save_state(state, config.roms_root)
    console.print(
        f"[cyan]{short}:[/cyan] verified {verified}, mismatched {mismatched}"
    )


@app.command()
def init(
    force: Annotated[
        bool, typer.Option("--force", help="Overwrite existing files")
    ] = False,
    directory: Annotated[
        Path | None,
        typer.Option(
            "--dir",
            help="Target directory for initialized files (defaults to current directory)",
        ),
    ] = None,
    config_path: Annotated[
        Path | None,
        typer.Option(
            "--config",
            help="Target path for config.yml (places overrides.yml alongside it)",
        ),
    ] = None,
) -> None:
    """Create config.yml, overrides.yml, .env.example, and bootstrap dats/ layout."""

    if config_path is not None:
        resolved_cfg = config_path.expanduser()
        target_dir = (
            directory.expanduser() if directory is not None else resolved_cfg.parent
        )
        cfg_dest = resolved_cfg
        overrides_dest = resolved_cfg.with_name("overrides.yml")
    else:
        target_dir = directory.expanduser() if directory is not None else Path.cwd()
        cfg_dest = target_dir / "config.yml"
        overrides_dest = target_dir / "overrides.yml"

    target_dir.mkdir(parents=True, exist_ok=True)
    cfg_dest.parent.mkdir(parents=True, exist_ok=True)

    targets: list[tuple[Path, Path]] = [
        (cfg_dest, _resources.find_data_file("config.yml.example")),
        (overrides_dest, _resources.find_data_file("overrides.yml.example")),
        (target_dir / ".env.example", _resources.find_data_file(".env.example")),
    ]
    for dest, example_path in targets:
        label = dest.name if dest.parent == Path.cwd() else str(dest)
        if dest.exists() and not force:
            console.print(f"[yellow]skip[/yellow] {label} already exists")
            continue
        if not example_path.exists():
            console.print(
                f"[yellow]warn[/yellow] {example_path} not found; skipping {label}"
            )
            continue
        shutil.copyfile(example_path, dest)
        console.print(f"[green]created[/green] {label}")

    dats_dir = target_dir / "dats"
    bootstrap_dats(dats_dir)
    console.print(f"[green]ensured[/green] {dats_dir}/ structure")

    consoles_src = _resources.find_data_file("consoles.yml")
    consoles_dst = target_dir / "consoles.yml"
    if consoles_src.exists() and not consoles_dst.exists():
        shutil.copyfile(consoles_src, consoles_dst)
        label = consoles_dst.name if consoles_dst.parent == Path.cwd() else str(consoles_dst)
        console.print(f"[green]created[/green] {label}")


@app.command()
def consoles(
    console_class: Annotated[
        str | None,
        typer.Option("--class", help="Filter by console class (e.g. A, B, C)"),
    ] = None,
    show_all: Annotated[
        bool,
        typer.Option("--all", help="Include unsupported/out-of-scope classes (D, E, F)"),
    ] = False,
    config_path: Annotated[
        Path | None, typer.Option("--config", help="Path to config.yml")
    ] = None,
) -> None:
    """List configured consoles, available sources, and local library counts."""

    _, consoles_yml = _load_consoles_or_exit()
    entries: list[dict[str, Any]] = list(consoles_yml.get("consoles", []) or [])

    if console_class is not None:
        target_class = console_class.strip().upper()
        entries = [
            e for e in entries if str(e.get("class", "")).upper() == target_class
        ]
    elif not show_all:
        entries = [
            e for e in entries if is_supported_class(str(e.get("class", "")))
        ]

    cfg = _load_optional_config(config_path)
    console.print(_build_consoles_table(entries, cfg))


@app.command()
def download(
    console_name: Annotated[
        str | None,
        typer.Option(
            "--console",
            help="Single console shortname (e.g. virtualboy). Omit to process all.",
        ),
    ] = None,
    limit: Annotated[
        int | None,
        typer.Option(
            "--limit",
            min=1,
            help="Max games per console (overrides config.default_limit)",
        ),
    ] = None,
    dry_run: Annotated[
        bool, typer.Option("--dry-run", help="Print game list without downloading")
    ] = False,
    no_torrent: Annotated[
        bool,
        typer.Option("--no-torrent", help="Skip qBittorrent/torrent sources for this run"),
    ] = False,
    verbose: Annotated[
        bool,
        typer.Option(
            "--verbose",
            "-v",
            help="Print per-game event lines during download (uses event bus).",
        ),
    ] = False,
    refresh: Annotated[
        bool,
        typer.Option(
            "--refresh/--no-refresh",
            help="Force refresh cached game catalogs instead of using cached wantlists.",
        ),
    ] = False,
    write_report: Annotated[
        bool,
        typer.Option(
            "--report/--no-report",
            help="Write coverage.md report after download completes.",
        ),
    ] = True,
    extract: Annotated[
        bool | None,
        typer.Option(
            "--extract/--no-extract",
            help="Override config.extract_archives for this run.",
        ),
    ] = None,
    config_path: Annotated[
        Path | None, typer.Option("--config", help="Path to config.yml")
    ] = None,
) -> None:
    """Download ROMs for one or all consoles."""

    if limit is not None and limit < 1:
        console.print("[red]--limit must be at least 1[/red]")
        raise typer.Exit(2)

    resolved_config_path, config = _resolve_config(config_path)
    config.dry_run = dry_run
    if extract is not None:
        config.extract_archives = extract
    setup_logging(config.log_file)
    consoles_yml_path, consoles_yml = _load_consoles_or_exit()

    try:
        overrides = load_overrides(resolved_config_path.with_name("overrides.yml"))
    except ConfigError as exc:
        console.print(f"[red]{exc}[/red]")
        raise typer.Exit(2) from exc

    entries = _select_console_entries(consoles_yml, console_name)
    use_live = not verbose and not dry_run and sys.stdout.isatty() and console.is_terminal

    coordinator = install_signal_handlers()
    exit_code = 0
    for entry in entries:
        short: str = str(entry.get("shortname", "?"))
        klass: str = str(entry.get("class", "?"))
        if not is_supported_class(klass):
            console.print(
                f"[dim]SKIPPED: {short} (Class {klass}: "
                f"{entry.get('skip_reason') or 'out of scope'})[/dim]"
            )
            continue

        override = overrides.get(short)
        per_limit = _resolve_console_limit(limit, override, config.default_limit)

        ranked_titles, _ = get_or_fetch_wantlist(
            console_entry=entry,
            overrides=override,
            config=config,
            limit=0,
            force_refresh=refresh,
        )
        wantlist = resolve_download_set(ranked_titles, override, per_limit)

        console.print(
            f"[cyan]Console:[/cyan] {short} (Class {klass}) - selected: {len(wantlist)} games"
        )
        for title in wantlist[:5]:
            console.print(f"  - {title}")
        if len(wantlist) > 5:
            console.print(f"  ... and {len(wantlist) - 5} more")

        report = _run_console_download(
            entry=entry,
            short=short,
            wantlist=wantlist,
            config=config,
            consoles_yml=consoles_yml,
            coordinator=coordinator,
            no_torrent=no_torrent,
            use_live=use_live,
            verbose=verbose,
        )

        if not dry_run:
            if report.error:
                console.print(f"[red]{short} error:[/red] {report.error}")
                exit_code = 1
            else:
                console.print(
                    f"[green]{short}:[/green] attempted={report.attempted} "
                    f"acquired={report.acquired} failed={report.failed} "
                    f"unverified={report.unverified} cancelled={report.cancelled}"
                )
                if report.failed:
                    exit_code = 1
        if coordinator.stop_event.is_set():
            console.print("[yellow]stopped by signal; rerun to resume[/yellow]")
            exit_code = 130
            break

    if not dry_run:
        if write_report:
            coverage = generate_coverage_report(
                consoles_yml_path, config.roms_root, Path.cwd() / "coverage.md"
            )
            console.print(f"[green]Report:[/green] {coverage}")
        if exit_code:
            raise typer.Exit(exit_code)


@app.command()
def bios(
    console_name: Annotated[
        str, typer.Option("--console", help="Console shortname (e.g. psx, ps2, saturn)")
    ],
    limit: Annotated[
        int | None,
        typer.Option(
            "--limit",
            min=1,
            help="Limit BIOS files for a small probe run; default downloads all listed files.",
        ),
    ] = None,
    dry_run: Annotated[
        bool,
        typer.Option("--dry-run", help="Preview BIOS files without downloading"),
    ] = False,
    config_path: Annotated[
        Path | None, typer.Option("--config", help="Path to config.yml")
    ] = None,
) -> None:
    """Opt-in BIOS download to BIOS/{console}."""

    if limit is not None and limit < 1:
        console.print("[red]--limit must be at least 1[/red]")
        raise typer.Exit(2)

    _, config = _resolve_config(config_path)
    setup_logging(config.log_file)
    _, consoles_yml = _load_consoles_or_exit()
    if _resolve_console_entry(consoles_yml, console_name) is None:
        console.print(f"[red]Unknown console: {console_name}[/red]")
        raise typer.Exit(2)

    source = BiosSource()
    try:
        catalog = source.list_files(console_name)
    except SourceUnavailable as exc:
        console.print(f"[red]BIOS unavailable for {console_name}:[/red] {exc}")
        raise typer.Exit(2) from exc
    files = catalog.files[:limit] if limit is not None and limit > 0 else catalog.files
    if not files:
        console.print(f"[yellow]No BIOS files found for {catalog.console}[/yellow]")
        raise typer.Exit(1)
    target = Path(config.bios_root) / catalog.console
    console.print(
        f"[cyan]BIOS:[/cyan] {catalog.console} - {len(files)} file(s) -> {target}"
    )
    for bios_file in files[:10]:
        console.print(f"  - {bios_file.filename} [{bios_file.source}]")
    if len(files) > 10:
        console.print(f"  ... and {len(files) - 10} more")
    if dry_run:
        console.print("[dim]Dry run: no BIOS files downloaded.[/dim]")
        return
    try:
        paths = source.download(catalog.console, config.bios_root, limit=limit)
    except SourceUnavailable as exc:
        console.print(f"[red]BIOS download failed:[/red] {exc}")
        raise typer.Exit(1) from exc
    console.print(f"[green]BIOS complete:[/green] {len(paths)} file(s) in {target}")


@app.command()
def verify(
    console_name: Annotated[
        str | None, typer.Option("--console", help="Single console shortname")
    ] = None,
    config_path: Annotated[
        Path | None, typer.Option("--config", help="Path to config.yml")
    ] = None,
) -> None:
    """Rescan existing ROM files and update state with verification results."""

    _, config = _resolve_config(config_path)
    setup_logging(config.log_file)
    _, consoles_yml = _load_consoles_or_exit()
    dats_dir = resolve_data_path("dats")

    verify_entries = _select_console_entries(consoles_yml, console_name)
    for entry in verify_entries:
        _verify_console_dir(entry, consoles_yml, config, dats_dir)


@app.command()
def report(
    config_path: Annotated[
        Path | None, typer.Option("--config", help="Path to config.yml")
    ] = None,
    output: Annotated[
        Path | None,
        typer.Option(
            "--output",
            help="Output path (defaults to coverage.md for markdown; stdout for json unless set)",
        ),
    ] = None,
    format: Annotated[
        str,
        typer.Option("--format", help="Output format: markdown or json"),
    ] = "markdown",
    console_name: Annotated[
        str | None,
        typer.Option("--console", help="Filter report to a single console shortname"),
    ] = None,
) -> None:
    """Generate a coverage report (markdown or json) from state files."""

    fmt = format.strip().lower()
    if fmt not in {"markdown", "json"}:
        console.print(
            f"[red]Invalid format: {format} (expected 'markdown' or 'json')[/red]"
        )
        raise typer.Exit(2)

    _, config = _resolve_config(config_path)
    consoles_yml_path, consoles_yml = _load_consoles_or_exit()
    if (
        console_name is not None
        and _resolve_console_entry(consoles_yml, console_name) is None
    ):
        console.print(f"[red]Unknown console: {console_name}[/red]")
        raise typer.Exit(2)

    cov = compute_coverage(consoles_yml_path, config.roms_root)
    if console_name is not None:
        cov = filter_coverage_report(cov, console_name)

    if fmt == "json":
        rendered = write_coverage_json(cov, output)
        if output is not None:
            console.print(f"[green]Report written:[/green] {output}")
        else:
            typer.echo(rendered)
        return

    out_path = output if output is not None else Path("coverage.md")
    path = write_coverage_markdown(cov, out_path)
    console.print(f"[green]Report written:[/green] {path}")


@app.command()
def tui(
    config_path: Annotated[
        Path | None, typer.Option("--config", help="Path to config.yml")
    ] = None,
) -> None:
    """Launch the interactive TUI command center."""

    if not sys.stdout.isatty():
        console.print("[red]retrofetch tui requires an interactive terminal[/red]")
        raise typer.Exit(2)
    if os.environ.get("MSYSTEM"):
        console.print(
            "[red]MSYS2 / MinGW is not supported. Use Windows Terminal or a native POSIX shell.[/red]"
        )
        raise typer.Exit(2)
    if os.environ.get("PSEDIT"):
        console.print(
            "[red]PowerShell ISE is not supported. Use Windows Terminal.[/red]"
        )
        raise typer.Exit(2)

    resolved_config_path = resolve_config_path(config_path).expanduser().resolve()
    _, consoles_yml = _load_consoles_or_exit()
    overrides_path = resolved_config_path.with_name("overrides.yml")
    try:
        overrides = load_overrides(overrides_path)
    except ConfigError as exc:
        console.print(f"[red]{exc}[/red]")
        raise typer.Exit(2) from exc

    first_run = not resolved_config_path.exists()
    if first_run:
        library_root = default_library_root()
        minimal_config = Config(
            roms_root=library_root,
            bios_root=library_root.parent / "BIOS",
            cache_dir=resolved_config_path.parent / "cache",
            log_file=resolved_config_path.parent / "retrofetch.log",
        )
    else:
        try:
            minimal_config = load_config(resolved_config_path)
        except ConfigError as exc:
            console.print(f"[red]{exc}[/red]")
            raise typer.Exit(2) from exc
        setup_logging(minimal_config.log_file)

    from retrofetch.tui.app import RetrofetchApp

    tui_app = RetrofetchApp(
        config=minimal_config,
        config_path=resolved_config_path,
        overrides_path=overrides_path,
        consoles_yml=consoles_yml,
        overrides=overrides,
        first_run=first_run,
    )
    return_code = tui_app.run()
    if return_code == 2 and first_run:
        console.print("Setup cancelled. Run `retrofetch tui` again when ready.")
    # Clamp App[int] return value to the repo's allowed CLI exit codes (0, 1, 2).
    # Anything unexpected is treated as exit 1.
    if return_code not in (0, 1, 2):
        return_code = 0 if return_code is None else 1
    raise typer.Exit(return_code)
