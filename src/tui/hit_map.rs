use ratatui::layout::Rect;

use crate::tui::layout::UiAreas;
use crate::tui::state::FocusPane;

/// Logical keybind action triggered by clicking a TUI pill, chip, or button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    RunPlan,
    SaveAndApply,
    OpenEditor,
    FocusDrift,
    KeepDrift,
    AcceptDrift,
    AcceptModuleDrifts,
    PrevDrift,
    NextDrift,
    RestoreModule,
    RepairFailed,
    Quit,
    CancelRun,
    ToggleMouse,
    CycleFocus,
    ToggleSelectedModule,
    CycleAccounts,
    ToggleQuickOption,
    StartFilter,
}

/// Interactive region recorded during `render_ui` for render-synced mouse hit-testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    FocusPane(FocusPane),
    DismissOverlay,
    ToggleInspectorCollapse,
    ToggleActivityCollapse,
    ToggleActivityFollow,
    ToggleModulesOverlay,
    FocusFilterInput,
    ClearFilter,
    ModuleRow { index: usize },
    CycleAccounts,
    ToggleAccount(String),
    ToggleSelectedModule,
    ToggleQuickOption(usize),
    SelectDriftResource(usize),
    ShowSummary,
    TriggerKey(KeyAction),
}

/// Per-frame clickable screen rectangles populated during `render_ui`.
///
/// Regions are pushed in paint order (low-priority pane backgrounds first,
/// interactive controls and overlays last) so reverse-order hit-testing gives
/// topmost elements priority.
#[derive(Debug, Clone, Default)]
pub struct HitMap {
    pub areas: Option<UiAreas>,
    regions: Vec<(Rect, HitTarget)>,
}

impl HitMap {
    /// Clear recorded hit regions and store the current frame's computed `UiAreas`.
    pub fn reset(&mut self, areas: UiAreas) {
        self.areas = Some(areas);
        self.regions.clear();
    }

    /// Register a clickable rectangle if it has non-zero width and height.
    pub fn push(&mut self, rect: Rect, target: HitTarget) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.regions.push((rect, target));
    }

    /// Return the topmost (last-pushed) `HitTarget` containing `(col, row)`.
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&HitTarget> {
        self.regions.iter().rev().find_map(|(r, target)| {
            if r.width > 0
                && r.height > 0
                && col >= r.x
                && col < r.right()
                && row >= r.y
                && row < r.bottom()
            {
                Some(target)
            } else {
                None
            }
        })
    }

    /// Collect all recorded rectangles whose targets satisfy `predicate`.
    pub fn rects_for(&self, predicate: impl Fn(&HitTarget) -> bool) -> Vec<Rect> {
        self.regions
            .iter()
            .filter(|(_, target)| predicate(target))
            .map(|(rect, _)| *rect)
            .collect()
    }
}
