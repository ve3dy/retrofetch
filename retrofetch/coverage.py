from __future__ import annotations

from collections import Counter
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

from retrofetch.config import is_supported_class, load_consoles
from retrofetch.state import load_state


@dataclass
class ConsoleCoverage:
    shortname: str
    class_: str
    target: int
    acquired: int
    unverified: int
    failed: int
    pending: int
    status: str
    skipped_games: int = 0
    cancelled: int = 0


@dataclass
class CoverageReport:
    by_console: list[ConsoleCoverage]
    status_totals: Counter[str]
    class_totals: Counter[str]
    failed_games: list[tuple[str, str, str]]
    timestamp: str


def compute_coverage(consoles_yml_path: Path, roms_root: Path) -> CoverageReport:
    consoles_yml_path = Path(consoles_yml_path)
    roms_root = Path(roms_root)
    data = load_consoles(consoles_yml_path)
    consoles = data.get("consoles", [])

    status_totals: Counter[str] = Counter()
    class_totals: Counter[str] = Counter()
    by_console: list[ConsoleCoverage] = []
    failed_games: list[tuple[str, str, str]] = []

    for entry in consoles:
        shortname = entry.get("shortname", "?")
        class_ = entry.get("class", "?")
        class_totals[class_] += 1
        if not is_supported_class(class_):
            reason = entry.get("skip_reason", "skipped")
            by_console.append(
                ConsoleCoverage(
                    shortname=shortname,
                    class_=class_,
                    target=0,
                    acquired=0,
                    unverified=0,
                    failed=0,
                    pending=0,
                    status=f"SKIPPED: {reason}",
                )
            )
            status_totals["skipped"] += 1
            continue
        state = load_state(shortname, roms_root)
        counts: Counter[str] = Counter(g.status for g in state.games)
        acquired = counts.get("acquired", 0)
        unverified = counts.get("unverified", 0)
        failed = counts.get("failed", 0)
        pending = counts.get("pending", 0)
        skipped_games = counts.get("skipped", 0)
        cancelled = counts.get("cancelled", 0)
        target = len(state.games)
        status_totals["acquired"] += acquired
        status_totals["unverified"] += unverified
        status_totals["failed"] += failed
        status_totals["pending"] += pending
        if skipped_games:
            status_totals["skipped_games"] += skipped_games
        if cancelled:
            status_totals["cancelled"] += cancelled
        if target == 0:
            status = "not run"
        elif acquired == target:
            status = "complete"
        else:
            parts = [f"{acquired}/{target} acquired"]
            if failed > 0:
                parts.append(f"{failed} failed")
            if unverified > 0:
                parts.append(f"{unverified} unverified")
            if cancelled > 0:
                parts.append(f"{cancelled} cancelled")
            if skipped_games > 0:
                parts.append(f"{skipped_games} skipped")
            status = ", ".join(parts)
        by_console.append(
            ConsoleCoverage(
                shortname=shortname,
                class_=class_,
                target=target,
                acquired=acquired,
                unverified=unverified,
                failed=failed,
                pending=pending,
                status=status,
                skipped_games=skipped_games,
                cancelled=cancelled,
            )
        )
        for g in state.games:
            if g.status == "failed":
                last = g.attempts[-1] if g.attempts else None
                reason = last.result if last else "unknown"
                failed_games.append((shortname, g.title, reason))

    return CoverageReport(
        by_console=by_console,
        status_totals=status_totals,
        class_totals=class_totals,
        failed_games=failed_games,
        timestamp=datetime.now(timezone.utc).isoformat(),
    )


def filter_coverage_report(
    cov: CoverageReport, console_name: str
) -> CoverageReport:
    """Return a CoverageReport filtered to a single console shortname."""
    filtered_consoles = [
        c for c in cov.by_console if c.shortname == console_name
    ]
    filtered_failed = [f for f in cov.failed_games if f[0] == console_name]
    class_totals: Counter[str] = Counter()
    status_totals: Counter[str] = Counter()
    for c in filtered_consoles:
        class_totals[c.class_] += 1
        if not is_supported_class(c.class_):
            status_totals["skipped"] += 1
        else:
            status_totals["acquired"] += c.acquired
            status_totals["unverified"] += c.unverified
            status_totals["failed"] += c.failed
            status_totals["pending"] += c.pending
            if c.skipped_games:
                status_totals["skipped_games"] += c.skipped_games
            if c.cancelled:
                status_totals["cancelled"] += c.cancelled
    return CoverageReport(
        by_console=filtered_consoles,
        status_totals=status_totals,
        class_totals=class_totals,
        failed_games=filtered_failed,
        timestamp=cov.timestamp,
    )
