//! Formatting utilities, Unicode-safe display-width truncation, throughput ring buffer,
//! and clamped modal geometry helpers.

use std::collections::VecDeque;

use ratatui::layout::Rect;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Default sample capacity for [`ThroughputRing`] (120 samples = 30s at 250ms ticks).
pub const DEFAULT_THROUGHPUT_CAPACITY: usize = 120;

/// Format a transfer rate in bytes per second (e.g. `12.4 MB/s`, `512 B/s`).
#[must_use]
pub fn format_speed(bps: f64) -> String {
    if !bps.is_finite() || bps < 0.5 {
        return "0 B/s".to_string();
    }
    const UNITS: [&str; 5] = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"];
    let mut value = bps;
    let mut unit_idx = 0;
    while value >= 1024.0 && unit_idx < UNITS.len() - 1 {
        value /= 1024.0;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{value:.0} {}", UNITS[unit_idx])
    } else {
        format!("{value:.1} {}", UNITS[unit_idx])
    }
}

/// Format a byte count using binary units (e.g. `0 B`, `1.5 KB`, `12.4 MB`, `2.0 GB`).
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit_idx = 0;
    while value >= 1024.0 && unit_idx < UNITS.len() - 1 {
        value /= 1024.0;
        unit_idx += 1;
    }
    format!("{value:.1} {}", UNITS[unit_idx])
}

/// Format an estimated time remaining in seconds (e.g. `45s`, `3m 05s`, `1h 12m`).
#[must_use]
pub fn format_eta(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

/// Truncate `text` to fit within `max_width` terminal display cells, appending `…`
/// when truncated.
///
/// Uses Unicode grapheme clusters and display widths so UTF-8 code points,
/// multi-cell CJK characters, and ZWJ emoji are never split or overflowed.
#[must_use]
pub fn truncate_cells(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let budget = max_width - 1;
    let mut out = String::new();
    let mut used = 0usize;

    for grapheme in UnicodeSegmentation::graphemes(text, true) {
        let w = UnicodeWidthStr::width(grapheme);
        if used + w > budget {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }

    out.push('…');
    out
}

/// Fixed-capacity ring buffer of transfer throughput samples (`bytes/sec`).
#[derive(Debug, Clone)]
pub struct ThroughputRing {
    samples: VecDeque<u64>,
    capacity: usize,
}

impl Default for ThroughputRing {
    fn default() -> Self {
        Self::new(DEFAULT_THROUGHPUT_CAPACITY)
    }
}

impl ThroughputRing {
    /// Create a new ring buffer with the given sample capacity (minimum 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Push a new bytes/sec sample, evicting the oldest sample if full.
    pub fn push(&mut self, bps: u64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(bps);
    }

    /// Return all samples ordered from oldest to newest (ready for `Sparkline::data`).
    #[must_use]
    pub fn as_slice_ordered(&self) -> Vec<u64> {
        self.samples.iter().copied().collect()
    }

    /// Most recently pushed bytes/sec sample, or `0` if empty.
    #[must_use]
    pub fn current_bps(&self) -> u64 {
        self.samples.back().copied().unwrap_or(0)
    }

    /// Maximum bytes/sec sample currently in the ring, or `0` if empty.
    #[must_use]
    pub fn peak_bps(&self) -> u64 {
        self.samples.iter().copied().max().unwrap_or(0)
    }

    /// Arithmetic mean of samples currently in the ring, or `0` if empty.
    #[must_use]
    pub fn avg_bps(&self) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        let sum: u128 = self.samples.iter().map(|&v| u128::from(v)).sum();
        (sum / (self.samples.len() as u128)) as u64
    }

    /// Number of stored samples.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Returns `true` if no samples have been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Maximum number of samples retained.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Remove all stored samples.
    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Compute a centered rectangle sized to `percent_x`% × `percent_y`% of `area`.
///
/// Percentages are clamped to `0..=100` and the returned rect is always contained
/// inside `area`, including for `0×0` and tiny terminals.
#[must_use]
pub fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let px = percent_x.min(100);
    let py = percent_y.min(100);

    let width = ((u32::from(area.width) * u32::from(px)) / 100) as u16;
    let height = ((u32::from(area.height) * u32::from(py)) / 100) as u16;

    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height) / 2);

    Rect::new(x, y, width, height)
}

/// Compute a centered modal rectangle of at most `max_w` × `max_h`, safely clamped to `area`.
#[must_use]
pub fn fixed_modal_rect(max_w: u16, max_h: u16, area: Rect) -> Rect {
    let width = max_w.min(area.width);
    let height = max_h.min(area.height);

    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height) / 2);

    Rect::new(x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers_handle_edges() {
        assert_eq!(format_speed(0.0), "0 B/s");
        assert_eq!(format_speed(-10.0), "0 B/s");
        assert_eq!(format_speed(f64::NAN), "0 B/s");
        assert_eq!(format_speed(512.0), "512 B/s");
        assert_eq!(format_speed(1024.0), "1.0 KB/s");
        assert_eq!(format_speed(12.4 * 1024.0 * 1024.0), "12.4 MB/s");

        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0 GB");

        assert_eq!(format_eta(0), "0s");
        assert_eq!(format_eta(59), "59s");
        assert_eq!(format_eta(65), "1m 05s");
        assert_eq!(format_eta(3665), "1h 01m");
    }

    #[test]
    fn truncate_cells_handles_ascii_cjk_and_emoji() {
        assert_eq!(truncate_cells("Super Mario", 0), "");
        assert_eq!(truncate_cells("Super Mario", 1), "…");
        assert_eq!(truncate_cells("Super Mario", 11), "Super Mario");
        assert_eq!(truncate_cells("Super Mario", 6), "Super…");

        // CJK characters are 2 display cells each.
        let cjk = "ドラゴンクエスト"; // 8 chars = 16 cells
        let t = truncate_cells(cjk, 7);
        assert!(UnicodeWidthStr::width(t.as_str()) <= 7);
        assert_eq!(t, "ドラゴ…"); // 3*2 + 1 = 7 cells

        // Even width 6 can only fit 2 CJK chars (4 cells) + ellipsis (1 cell) = 5 cells.
        let t6 = truncate_cells(cjk, 6);
        assert!(UnicodeWidthStr::width(t6.as_str()) <= 6);
        assert_eq!(t6, "ドラ…");

        // Multi-codepoint ZWJ emoji must never be split.
        let emoji = "🎮👨‍👩‍👧‍👦Game";
        let te = truncate_cells(emoji, 5);
        assert!(UnicodeWidthStr::width(te.as_str()) <= 5);
        assert!(te.ends_with('…'));
        assert!(te.starts_with('🎮'));
    }

    #[test]
    fn throughput_ring_tracks_order_and_stats() {
        let mut ring = ThroughputRing::new(3);
        assert!(ring.is_empty());
        assert_eq!(ring.current_bps(), 0);
        assert_eq!(ring.peak_bps(), 0);
        assert_eq!(ring.avg_bps(), 0);

        ring.push(100);
        ring.push(300);
        ring.push(200);
        assert_eq!(ring.as_slice_ordered(), vec![100, 300, 200]);
        assert_eq!(ring.current_bps(), 200);
        assert_eq!(ring.peak_bps(), 300);
        assert_eq!(ring.avg_bps(), 200);

        // Evicts oldest (100) when pushing 4th sample.
        ring.push(400);
        assert_eq!(ring.as_slice_ordered(), vec![300, 200, 400]);
        assert_eq!(ring.current_bps(), 400);
        assert_eq!(ring.peak_bps(), 400);
        assert_eq!(ring.avg_bps(), 300);
    }

    #[test]
    fn modal_rects_clamp_safely_for_zero_and_tiny_areas() {
        let zero = Rect::new(0, 0, 0, 0);
        assert_eq!(centered_rect(80, 80, zero), zero);
        assert_eq!(fixed_modal_rect(70, 20, zero), zero);

        let tiny = Rect::new(5, 3, 40, 12);
        let modal = fixed_modal_rect(80, 24, tiny);
        assert_eq!(modal, tiny);

        let pct = centered_rect(150, 200, tiny);
        assert_eq!(pct, tiny);

        let normal = Rect::new(0, 0, 100, 40);
        let mid = fixed_modal_rect(60, 20, normal);
        assert_eq!(mid, Rect::new(20, 10, 60, 20));
    }
}
