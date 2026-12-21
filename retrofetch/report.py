from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from retrofetch._fs import atomic_write_text
from retrofetch.coverage import CoverageReport, compute_coverage


def _md_inline(value: object) -> str:
    text = str(value).replace("\r\n", " ").replace("\r", " ").replace("\n", " ")
    return text.replace("\\", "\\\\").replace("`", "\\`")


def _md_cell(value: object) -> str:
    return _md_inline(value).replace("|", "\\|")


def coverage_to_dict(report: CoverageReport) -> dict[str, Any]:
    return {
        "timestamp": report.timestamp,
        "class_totals": dict(sorted(report.class_totals.items())),
        "status_totals": dict(sorted(report.status_totals.items())),
        "consoles": [
            {
                "shortname": c.shortname,
                "class": c.class_,
                "target": c.target,
                "acquired": c.acquired,
                "unverified": c.unverified,
                "failed": c.failed,
                "pending": c.pending,
                "status": c.status,
            }
            for c in report.by_console
        ],
        "failed_games": [
            {"console": short, "title": title, "reason": reason}
            for short, title, reason in report.failed_games
        ],
    }


def write_coverage_json(
    report: CoverageReport, output_path: Path | None = None
) -> str:
    rendered = json.dumps(coverage_to_dict(report), indent=2)
    if output_path is not None:
        atomic_write_text(Path(output_path), rendered + "\n", fsync=True)
    return rendered


def write_coverage_markdown(report: CoverageReport, output_path: Path) -> Path:
    lines: list[str] = []
    lines.append("# retrofetch Coverage Report")
    lines.append("")
    lines.append(f"Generated: {report.timestamp}")
    lines.append("")
    lines.append("## Summary")
    lines.append("")
    lines.append(f"- Classes: {dict(sorted(report.class_totals.items()))}")
    lines.append(f"- Game statuses: {dict(sorted(report.status_totals.items()))}")
    lines.append("")
    lines.append("## Per-console")
    lines.append("")
    lines.append(
        "| Console | Class | Target | Acquired | Unverified | Failed | Pending | Status |"
    )
    lines.append("|---|---|---|---|---|---|---|---|")
    for console in report.by_console:
        lines.append(
            f"| {_md_cell(console.shortname)} | {_md_cell(console.class_)} | {console.target} | {console.acquired} | {console.unverified} | "
            f"{console.failed} | {console.pending} | {_md_cell(console.status)} |"
        )
    lines.append("")

    if report.failed_games:
        lines.append("## Failed games")
        lines.append("")
        for shortname, title, reason in report.failed_games:
            lines.append(
                f"- {_md_inline(shortname)}: {_md_inline(title)} — {_md_inline(reason)}"
            )
        lines.append("")

    output_path = Path(output_path)
    atomic_write_text(output_path, "\n".join(lines), fsync=True)
    return output_path


def generate_coverage_report(
    consoles_yml_path: Path,
    roms_root: Path,
    output_path: Path = Path("coverage.md"),
) -> Path:
    report = compute_coverage(consoles_yml_path, roms_root)
    return write_coverage_markdown(report, output_path)
