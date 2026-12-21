//! Immediate-mode layout hit-testing, scroll-area resolution, and double-click detection.

use std::time::{Duration, Instant};

use ratatui::layout::{Position, Rect};

/// Default maximum interval between two clicks on the same target to count as a double-click.
pub const DEFAULT_DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Logical pane identifier for focus routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneId {
    ConsoleRail,
    PreviewPane,
    CatalogTable,
    FilterInput,
    SearchInput,
    SearchResults,
    ActiveTransfers,
    TransferLog,
    BiosConsoleList,
    BiosFileList,
    HistoryTable,
    CoverageTable,
    SettingsForm,
    DirPickerInput,
    DirPickerList,
    Modal,
}

/// Logical scrollable region identifier for mouse-wheel routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScrollAreaId {
    ConsoleList,
    PreviewList,
    CatalogTable,
    SearchResults,
    ActiveTransfers,
    TransferLog,
    BiosConsoleList,
    BiosFileList,
    HistoryTable,
    CoverageTable,
    SettingsForm,
    DirPickerList,
    HelpOverlay,
}

/// Clickable or scrollable element recorded during frame rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HitTarget {
    ConsoleRow(usize),
    CatalogRow(usize),
    PreviewRow(usize),
    SearchRow(usize),
    HistoryRow(usize),
    CoverageRow(usize),
    BiosRow(usize),
    SettingsField(usize),
    DirEntry(usize),
    Pane(PaneId),
    ActionButton(&'static str),
    Tab(usize),
    ModalBackdrop,
    ScrollArea(ScrollAreaId),
}

/// Per-frame hit-testing registry.
///
/// Entries are recorded in painter's order; the **last-registered** matching target wins,
/// so modals and modal backdrops naturally occlude underlying panes.
#[derive(Debug, Default, Clone)]
pub struct LayoutHitMap {
    entries: Vec<(Rect, HitTarget)>,
}

impl LayoutHitMap {
    /// Create an empty hit map.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Clear all recorded regions at the start of a new frame.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Register a clickable or scrollable target for `rect`.
    /// Empty rectangles (`width == 0 || height == 0`) are ignored.
    pub fn register(&mut self, rect: Rect, target: HitTarget) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.entries.push((rect, target));
    }

    /// Return the topmost (last-registered) hit target containing `(col, row)`.
    #[must_use]
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&HitTarget> {
        let pos = Position::new(col, row);
        self.entries
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, target)| target)
    }

    /// Return the topmost scrollable area containing `(col, row)`.
    ///
    /// Stops at [`HitTarget::ModalBackdrop`] so mouse-wheel events never leak through
    /// an open modal to underlying screens.
    #[must_use]
    pub fn scroll_target(&self, col: u16, row: u16) -> Option<ScrollAreaId> {
        let pos = Position::new(col, row);
        for (rect, target) in self.entries.iter().rev() {
            if !rect.contains(pos) {
                continue;
            }
            match target {
                HitTarget::ScrollArea(id) => return Some(*id),
                HitTarget::ModalBackdrop => return None,
                _ => {}
            }
        }
        None
    }

    /// Number of registered hit regions in the current frame.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no hit regions are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Tracks consecutive clicks to detect double-clicks on the same [`HitTarget`].
#[derive(Debug, Clone)]
pub struct ClickTracker {
    last_target: Option<HitTarget>,
    last_time: Option<Instant>,
    window: Duration,
}

impl Default for ClickTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ClickTracker {
    /// Create a tracker with the default 400ms double-click threshold.
    #[must_use]
    pub fn new() -> Self {
        Self::with_window(DEFAULT_DOUBLE_CLICK_WINDOW)
    }

    /// Create a tracker with a custom double-click window.
    #[must_use]
    pub fn with_window(window: Duration) -> Self {
        Self {
            last_target: None,
            last_time: None,
            window,
        }
    }

    /// Record a click on `target` at the current time.
    /// Returns `true` if this completes a double-click.
    pub fn register_click(&mut self, target: HitTarget) -> bool {
        self.register_click_at(target, Instant::now())
    }

    /// Deterministic click registration at an explicit timestamp `now`.
    /// Returns `true` if this completes a double-click on the same target within the window.
    pub fn register_click_at(&mut self, target: HitTarget, now: Instant) -> bool {
        if self.last_target == Some(target)
            && self
                .last_time
                .is_some_and(|prev| now.saturating_duration_since(prev) <= self.window)
        {
            self.reset();
            return true;
        }
        self.last_target = Some(target);
        self.last_time = Some(now);
        false
    }

    /// Clear any pending first-click state.
    pub fn reset(&mut self) {
        self.last_target = None;
        self.last_time = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_map_last_registered_wins_and_modal_occludes() {
        let mut map = LayoutHitMap::new();
        let screen = Rect::new(0, 0, 80, 24);
        let row_rect = Rect::new(2, 5, 30, 1);
        let modal_btn = Rect::new(20, 10, 12, 1);

        map.register(screen, HitTarget::ScrollArea(ScrollAreaId::CatalogTable));
        map.register(row_rect, HitTarget::CatalogRow(3));
        assert_eq!(map.hit_test(5, 5), Some(&HitTarget::CatalogRow(3)));
        assert_eq!(map.scroll_target(5, 5), Some(ScrollAreaId::CatalogTable));

        // Modal backdrop shadows underlying rows and scroll areas.
        map.register(screen, HitTarget::ModalBackdrop);
        map.register(modal_btn, HitTarget::ActionButton("confirm"));

        assert_eq!(map.hit_test(5, 5), Some(&HitTarget::ModalBackdrop));
        assert_eq!(map.scroll_target(5, 5), None);
        assert_eq!(
            map.hit_test(22, 10),
            Some(&HitTarget::ActionButton("confirm"))
        );

        // Scroll area registered inside the modal still works above the backdrop.
        let modal_list = Rect::new(15, 6, 40, 8);
        map.register(
            modal_list,
            HitTarget::ScrollArea(ScrollAreaId::DirPickerList),
        );
        assert_eq!(map.scroll_target(20, 8), Some(ScrollAreaId::DirPickerList));
        assert_eq!(map.scroll_target(5, 5), None);

        map.clear();
        assert!(map.is_empty());
        assert_eq!(map.hit_test(22, 10), None);
    }

    #[test]
    fn empty_rects_are_ignored() {
        let mut map = LayoutHitMap::new();
        map.register(Rect::new(0, 0, 0, 0), HitTarget::ConsoleRow(0));
        map.register(Rect::new(0, 0, 10, 0), HitTarget::ConsoleRow(1));
        map.register(Rect::new(0, 0, 0, 10), HitTarget::ConsoleRow(2));
        assert!(map.is_empty());
        assert_eq!(map.hit_test(0, 0), None);
    }

    #[test]
    fn double_click_tracker_respects_window_and_target() {
        let mut tracker = ClickTracker::new();
        let t0 = Instant::now();

        // First click is never a double-click.
        assert!(!tracker.register_click_at(HitTarget::ConsoleRow(2), t0));
        // Second click on same target within 400ms is a double-click.
        assert!(
            tracker.register_click_at(HitTarget::ConsoleRow(2), t0 + Duration::from_millis(250))
        );
        // Third immediate click starts a fresh sequence (not another double-click).
        assert!(
            !tracker.register_click_at(HitTarget::ConsoleRow(2), t0 + Duration::from_millis(300))
        );
        // Different target resets sequence.
        assert!(
            !tracker.register_click_at(HitTarget::ConsoleRow(3), t0 + Duration::from_millis(350))
        );
        // Same target after window expires (> 400ms) is not a double-click.
        assert!(
            !tracker.register_click_at(HitTarget::ConsoleRow(3), t0 + Duration::from_millis(800))
        );
    }
}
