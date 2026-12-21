"""Shared status presentation, badges, and metric formatting for TUI screens."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Literal

from rich.text import Text

StatusContext = Literal["browser", "history"]
CoverageMetricKind = Literal["acquired", "unverified", "failed"]


@dataclass(frozen=True)
class StatusBadge:
    label: str
    style: str = ""
    css_class: str = ""


def cell_text(value: str, width: int, *, style: str = "") -> Text:
    text = Text(value, style=style)
    if text.cell_len > width:
        text.truncate(max(0, width - 3), overflow="crop")
        text.append("...", style=style)
    return text


def format_progress_bar(downloaded: int, total: int, width: int = 10) -> str:
    if total <= 0:
        return ""
    ratio = min(1.0, max(0.0, downloaded / total))
    filled = round(ratio * width)
    return f"{'█' * filled}{'░' * (width - filled)} {ratio * 100:.0f}%"


def format_speed(bps: float) -> str:
    if bps >= 1024 * 1024:
        return f"{bps / (1024 * 1024):.1f} MB/s"
    return f"{bps / 1024:.0f} KB/s"


def format_bytes(value: float) -> str:
    size = max(0.0, value)
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if size < 1024 or unit == "TB":
            return f"{size:.0f} {unit}" if unit == "B" else f"{size:.1f} {unit}"
        size /= 1024
    return "0 B"


def format_eta(seconds: int) -> str:
    hours, remainder = divmod(max(0, seconds), 3600)
    minutes, seconds = divmod(remainder, 60)
    if hours:
        return f"{hours}h {minutes}m"
    if minutes:
        return f"{minutes}m {seconds}s"
    return f"{seconds}s"


def queue_checkbox(queued: bool) -> Text:
    return Text("[x]", style="bold cyan") if queued else Text("[ ]", style="dim")


def console_sidebar_label(
    shortname: str, klass: str, display_name: str, queued_count: int
) -> str:
    del shortname
    badge = f"[{klass}]" if klass else "[?]"
    if queued_count > 0:
        return f"{badge} {display_name} [{queued_count} queued]"
    return f"{badge} {display_name}"


def present_live_activity(activity: str) -> StatusBadge:
    low = activity.casefold()
    if "fail" in low:
        return StatusBadge(activity, "red", "status-failed")
    if low == "downloaded":
        return StatusBadge(activity, "green", "status-acquired")
    if "cancel" in low or "skip" in low:
        return StatusBadge(activity, "dim", "status-pending")
    return StatusBadge(activity, "cyan", "status-pending")


def present_persisted_status(
    status: str, *, context: StatusContext = "browser"
) -> StatusBadge:
    if context == "history":
        labels = {
            "acquired": StatusBadge("Downloaded", "green", "status-acquired"),
            "unverified": StatusBadge("Downloaded", "yellow", "status-unverified"),
            "failed": StatusBadge("Failed", "red", "status-failed"),
            "cancelled": StatusBadge("Cancelled", "dim", "status-pending"),
            "skipped": StatusBadge("Skipped", "dim", "status-pending"),
            "pending": StatusBadge("In progress", "cyan", "status-pending"),
        }
        return labels.get(status, StatusBadge(status.capitalize(), "dim", "status-pending"))

    browser_labels = {
        "acquired": StatusBadge("Verified", "green", "status-acquired"),
        "verified": StatusBadge("Verified", "green", "status-acquired"),
        "unverified": StatusBadge("Unverified", "yellow", "status-unverified"),
        "failed": StatusBadge("Failed", "red", "status-failed"),
        "cancelled": StatusBadge("Cancelled", "dim", "status-pending"),
        "skipped": StatusBadge("Skipped", "dim", "status-pending"),
        "pending": StatusBadge("In progress", "cyan", "status-pending"),
    }
    return browser_labels.get(status, StatusBadge("", ""))


def present_wantlist_title(
    *,
    live_activity: str = "",
    persisted_status: str = "",
    excluded: bool = False,
    queued: bool = False,
) -> StatusBadge:
    if live_activity:
        return present_live_activity(live_activity)
    if excluded:
        return StatusBadge("Excluded", "dim")
    if persisted_status:
        badge = present_persisted_status(persisted_status, context="browser")
        if badge.label:
            return badge
    if queued:
        return StatusBadge("Queued", "cyan")
    return StatusBadge("", "")


def present_verification_label(verification: str | None) -> str:
    return {
        "verified": "Verified",
        "unverified": "Not checked",
        "not_applicable": "Not applicable",
    }.get(verification or "", "Not checked")


def present_download_record(
    outcome: str,
    title: str,
    *,
    detail: str = "",
    verification: str = "",
) -> tuple[str, str]:
    if outcome == "downloaded" and verification == "unverified":
        return f"UNVERIFIED: {title}", "unverified"
    if outcome == "failed":
        text = f"FAILED: {title}"
        if detail:
            text += f"\n{detail}"
        return text, "failed"
    if outcome == "downloaded":
        return f"DOWNLOADED: {title}", "acquired"
    return f"{outcome.upper()}: {title}", "pending"


def present_coverage_count(
    count: int, kind: CoverageMetricKind, *, bold: bool = False
) -> Text:
    color = {
        "acquired": "green",
        "unverified": "yellow",
        "failed": "red",
    }[kind]
    if count:
        style = f"bold {color}" if bold else color
    else:
        style = "bold" if bold else ""
    return Text(str(count), style=style)
