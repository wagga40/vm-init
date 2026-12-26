use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Local;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::config::accounts::TargetAccount;
use crate::config::{Config, ModuleId};
use crate::events::{AppEvent, LogLevel, NoteKind};
use crate::inventory::{Inventory, InventoryLoadState};
use crate::modules::{protected_apt_packages, registry, NoteRecord, ToolTally};
use crate::orchestrator::{RunMode, RunSummary};
use crate::output::strip_ansi;
use crate::reconcile::report::ModuleStatus;
use crate::reconcile::{DiffHunk, DiffLine, DriftDetails, DriftField, DriftFileDiff};
use crate::runtime::Redactor;
use crate::tui::hit_map::{HitMap, HitTarget, KeyAction};

const MAX_ACTIVITY_ENTRIES: usize = 5000;
const PROMPT_WARNING_WINDOW: Duration = Duration::from_secs(60);
pub const FINISH_ANIM_DURATION: Duration = Duration::from_millis(1500);
pub const SETUP_PLAN_ANIM_DURATION: Duration = Duration::from_millis(1000);
pub const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    Setup,
    Apply,
    Plan,
    Status,
    RepairFailed,
}

impl TuiMode {
    pub fn is_readonly(self) -> bool {
        matches!(self, TuiMode::Plan | TuiMode::Status)
    }

    pub fn run_mode(self) -> RunMode {
        match self {
            TuiMode::Plan => RunMode::Plan,
            TuiMode::Status => RunMode::Status,
            TuiMode::Setup | TuiMode::Apply | TuiMode::RepairFailed => RunMode::Apply,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Setup,
    Planning,
    Applying,
    Verifying,
    Stopping,
    Complete,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollapseState {
    AutoCollapsed,
    AutoExpanded,
    PinnedCollapsed,
    PinnedExpanded,
}

impl CollapseState {
    pub fn is_expanded(self) -> bool {
        matches!(self, Self::AutoExpanded | Self::PinnedExpanded)
    }

    pub fn toggle_manual(&mut self) {
        *self = match *self {
            Self::AutoCollapsed | Self::PinnedCollapsed => Self::PinnedExpanded,
            Self::AutoExpanded | Self::PinnedExpanded => Self::PinnedCollapsed,
        };
    }

    pub fn on_run_started(&mut self) {
        if *self == Self::AutoCollapsed {
            *self = Self::AutoExpanded;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Modules,
    Inspector,
    ActivityLog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleVisualStatus {
    Disabled,
    Excluded,
    Queued,
    Running,
    Ok,
    Drift,
    Warned,
    NeedsAction,
    Failed,
    Blocked,
    NotRun,
    PendingRemoval,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleEntry {
    pub id: ModuleId,
    pub description: &'static str,
    pub enabled: bool,
    pub excluded: bool,
    pub removal_targeted: bool,
    pub status: ModuleVisualStatus,
    pub detail: String,
    pub elapsed_ms: Option<u64>,
    pub progress_percent: Option<u8>,
    pub last_outcome: String,
    pub plan_lines: Vec<String>,
}

/// Overall outcome classification for a finished run, used across Header,
/// Finish Banner, and exit recap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishOutcome {
    Success,
    Attention,
    Failed,
}

/// One-shot completion sweep animation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishAnimation {
    pub elapsed: Duration,
    pub duration: Duration,
    pub outcome: FinishOutcome,
    pub is_setup_plan: bool,
}

impl FinishAnimation {
    /// Normalized animation progress in `0.0..=1.0`.
    pub fn progress(&self) -> f32 {
        if self.duration.is_zero() {
            return 1.0;
        }
        (self.elapsed.as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftResolution {
    Unresolved,
    KeptSession,
    AcceptedPersisted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftEntry {
    pub module: ModuleId,
    pub key: String,
    pub resource: String,
    pub expected: String,
    pub observed: String,
    /// Unsanitized snapshot values for baseline persistence only; never render.
    pub raw_expected: String,
    pub raw_observed: String,
    pub reason: String,
    pub baseline_status: String,
    pub acceptable: bool,
    pub details: DriftDetails,
    pub resolution: DriftResolution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEntry {
    pub timestamp: String,
    pub module: Option<ModuleId>,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirewallCountdownState {
    pub seconds_remaining: u64,
    pub total_seconds: u64,
    pub remaining: Duration,
    pub deadline_epoch: Option<u64>,
}

impl FirewallCountdownState {
    pub fn new(seconds_remaining: u64, total_seconds: u64) -> Self {
        let total = total_seconds.max(seconds_remaining).max(1);
        Self {
            seconds_remaining,
            total_seconds: total,
            remaining: Duration::from_secs(seconds_remaining),
            deadline_epoch: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressState {
    pub module: Option<ModuleId>,
    pub phase: Option<String>,
    pub label: String,
    pub percent: Option<u8>,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    pub bytes_per_sec: Option<u64>,
    pub eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerTone {
    Info,
    Ok,
    Warn,
    Err,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BannerNotice {
    pub tone: BannerTone,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickOptionItem {
    pub key: &'static str,
    pub label: &'static str,
    pub value: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserAction {
    None,
    RunPlan,
    SaveAndApply,
    AcceptDrift { module: ModuleId, key: String },
    AcceptModuleDrifts(ModuleId),
    RestoreModule(ModuleId),
    RepairFailed,
    OpenEditor,
    CancelRun,
    SetMouseCapture(bool),
    Quit(i32),
}

pub struct AppState {
    pub mode: TuiMode,
    pub phase: RunPhase,
    pub config: Config,
    pub config_dirty: bool,
    pub inventory: Inventory,
    pub inventory_error: Option<String>,
    pub purge: bool,
    pub os_label: String,
    pub available_accounts: Vec<TargetAccount>,
    pub selected_users: Vec<String>,
    pub account_cycle_index: usize,
    pub only: Vec<ModuleId>,
    pub skip: Vec<ModuleId>,
    pub modules: Vec<ModuleEntry>,
    pub selected_module_idx: usize,
    pub selected_drift_idx: usize,
    pub selected_option_idx: usize,
    pub is_root: bool,
    pub last_run_mode: Option<RunMode>,
    pub follow_active_module: bool,
    pub focus: FocusPane,
    pub inspector_collapse: CollapseState,
    pub activity_collapse: CollapseState,
    pub show_compact_modules_overlay: bool,
    pub drift_view_active: bool,
    pub drift_view_dismissed: bool,
    pub inspector_scroll: u16,
    pub last_inspector_max_scroll: Cell<u16>,
    pub mouse_enabled: bool,
    pub hit_map: RefCell<HitMap>,
    last_module_click: Option<(Instant, usize)>,

    pub active_module: Option<ModuleId>,
    pub active_only_override: Option<Vec<ModuleId>>,
    partial_run_base_tally: Option<ToolTally>,
    pub active_index: usize,
    pub total_active: usize,
    pub current_step: Option<(Option<ModuleId>, String)>,
    pub progress: Option<ProgressState>,
    pub firewall_countdown: Option<FirewallCountdownState>,
    pub drifts: Vec<DriftEntry>,
    pub notes: Vec<NoteRecord>,
    pub tally: ToolTally,
    pub failed_modules: Vec<ModuleId>,
    pub finish_summary: Option<String>,
    pub has_finished_run: bool,
    pub finish_anim: Option<FinishAnimation>,
    finish_anim_triggered: bool,
    pub exit_code: i32,

    pub activity_logs: Vec<ActivityEntry>,
    pub activity_follow: bool,
    pub activity_scroll: usize,
    pub last_activity_viewport_h: Cell<usize>,
    pub filter_input_active: bool,
    pub filter_text: String,

    pub banner: Option<BannerNotice>,
    pub log_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub executable: String,

    pub anim_frame: u64,
    pub run_elapsed: Duration,
    pub prompt_timeout: Option<Duration>,
    pub idle_elapsed: Duration,
    pub prompt_timed_out: bool,
    pub redactor: Redactor,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: TuiMode,
        config: Config,
        os_label: String,
        available_accounts: Vec<TargetAccount>,
        selected_users: Vec<String>,
        only: Vec<ModuleId>,
        skip: Vec<ModuleId>,
        log_path: Option<PathBuf>,
        config_path: Option<PathBuf>,
        executable: String,
        prompt_timeout: Option<Duration>,
        redactor: Redactor,
    ) -> Self {
        let descriptions: BTreeMap<ModuleId, &'static str> = registry()
            .into_iter()
            .map(|m| (m.id(), m.description()))
            .collect();

        let modules = ModuleId::ALL
            .iter()
            .map(|&id| {
                let excluded = (!only.is_empty() && !only.contains(&id)) || skip.contains(&id);
                let enabled = config.is_enabled(id);
                let status = if excluded {
                    ModuleVisualStatus::Excluded
                } else if enabled {
                    ModuleVisualStatus::Queued
                } else {
                    ModuleVisualStatus::Disabled
                };
                ModuleEntry {
                    id,
                    description: descriptions.get(&id).copied().unwrap_or(""),
                    enabled,
                    excluded,
                    removal_targeted: false,
                    status,
                    detail: String::new(),
                    elapsed_ms: None,
                    progress_percent: None,
                    last_outcome: String::new(),
                    plan_lines: Vec::new(),
                }
            })
            .collect::<Vec<_>>();

        let total_active = modules.iter().filter(|m| m.enabled && !m.excluded).count();
        let initial_phase = match mode {
            TuiMode::Setup => RunPhase::Setup,
            TuiMode::Plan => RunPhase::Complete,
            TuiMode::Status => RunPhase::Complete,
            TuiMode::Apply | TuiMode::RepairFailed => RunPhase::Applying,
        };
        let initial_activity_collapse = match mode {
            TuiMode::Setup | TuiMode::Plan | TuiMode::Status => CollapseState::AutoCollapsed,
            TuiMode::Apply | TuiMode::RepairFailed => CollapseState::AutoCollapsed,
        };

        let mut resolved_selected_users = selected_users;
        if resolved_selected_users.is_empty() && !config.users.is_empty() {
            resolved_selected_users = config.users.clone();
        }
        if mode == TuiMode::Setup && resolved_selected_users.is_empty() {
            if let Some(first) = available_accounts.first() {
                resolved_selected_users.push(first.name.clone());
            }
        }

        let mut state = Self {
            mode,
            phase: initial_phase,
            config,
            config_dirty: false,
            inventory: Inventory::default(),
            inventory_error: None,
            purge: false,
            os_label,
            available_accounts,
            selected_users: resolved_selected_users,
            account_cycle_index: 0,
            only,
            skip,
            modules,
            selected_module_idx: 0,
            selected_drift_idx: 0,
            selected_option_idx: 0,
            is_root: false,
            last_run_mode: None,
            follow_active_module: true,
            focus: FocusPane::Modules,
            inspector_collapse: CollapseState::AutoExpanded,
            activity_collapse: initial_activity_collapse,
            show_compact_modules_overlay: false,
            drift_view_active: false,
            drift_view_dismissed: false,
            inspector_scroll: 0,
            last_inspector_max_scroll: Cell::new(u16::MAX),
            mouse_enabled: true,
            hit_map: RefCell::new(HitMap::default()),
            last_module_click: None,
            active_module: None,
            active_only_override: None,
            partial_run_base_tally: None,
            active_index: 0,
            total_active,
            current_step: None,
            progress: None,
            firewall_countdown: None,
            drifts: Vec::new(),
            notes: Vec::new(),
            tally: ToolTally::default(),
            failed_modules: Vec::new(),
            finish_summary: None,
            has_finished_run: false,
            finish_anim: None,
            finish_anim_triggered: false,
            exit_code: 0,
            activity_logs: Vec::new(),
            activity_follow: true,
            activity_scroll: 0,
            last_activity_viewport_h: Cell::new(15),
            filter_input_active: false,
            filter_text: String::new(),
            banner: None,
            log_path,
            config_path,
            executable,
            anim_frame: 0,
            run_elapsed: Duration::ZERO,
            prompt_timeout,
            idle_elapsed: Duration::ZERO,
            prompt_timed_out: false,
            redactor,
        };
        if mode == TuiMode::Setup {
            state.config.users = state.selected_users.clone();
        }
        state
    }

    pub fn with_inventory(mut self, load_state: InventoryLoadState) -> Self {
        self.set_inventory(load_state);
        self
    }

    pub fn with_purge(mut self, purge: bool) -> Self {
        self.purge = purge;
        self
    }

    /// Configure whether terminal mouse capture starts enabled.
    pub fn with_mouse_enabled(mut self, enabled: bool) -> Self {
        self.mouse_enabled = enabled;
        self
    }

    /// Record whether the current process has root privileges for status-mode acceptance.
    pub fn with_is_root(mut self, is_root: bool) -> Self {
        self.is_root = is_root;
        self
    }

    pub fn set_inventory(&mut self, load_state: InventoryLoadState) {
        match load_state {
            InventoryLoadState::Loaded(inv) => {
                self.inventory = inv;
                self.inventory_error = None;
            }
            InventoryLoadState::Unreadable(reason) => {
                self.inventory = Inventory::default();
                self.inventory_error = Some(reason.clone());
                self.set_banner(
                    BannerTone::Err,
                    format!("Inventory unreadable: {reason} — run with sudo or fix inventory.json"),
                );
            }
        }
        if !self.is_running()
            && (self.phase == RunPhase::Setup
                || (self.mode == TuiMode::Plan && self.finish_summary.is_none()))
        {
            self.refresh_setup_statuses();
        }
    }

    fn refresh_setup_statuses(&mut self) {
        let protected = protected_apt_packages(&self.config);
        for entry in &mut self.modules {
            entry.enabled = self.config.is_enabled(entry.id);
            let pending_removal = !entry.excluded
                && !entry.enabled
                && self
                    .inventory
                    .has_actionable_removal(entry.id, &self.config, &protected);
            entry.removal_targeted = pending_removal;
            entry.status = if entry.excluded {
                ModuleVisualStatus::Excluded
            } else if entry.enabled {
                ModuleVisualStatus::Queued
            } else if pending_removal {
                ModuleVisualStatus::PendingRemoval
            } else {
                ModuleVisualStatus::Disabled
            };
        }
        self.total_active = self
            .modules
            .iter()
            .filter(|m| m.enabled && !m.excluded)
            .count();
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.phase,
            RunPhase::Planning | RunPhase::Applying | RunPhase::Verifying | RunPhase::Stopping
        )
    }

    /// True once a run has genuinely completed or failed (distinguished from
    /// initial pre-worker `Plan`/`Status` state).
    pub fn is_finished(&self) -> bool {
        self.has_finished_run && matches!(self.phase, RunPhase::Complete | RunPhase::Failed)
    }

    /// Classify the overall outcome of a finished run so Header, Finish Banner,
    /// and exit recap share one source of truth.
    pub fn finish_outcome(&self) -> FinishOutcome {
        if self.phase == RunPhase::Failed || self.exit_code != 0 || !self.failed_modules.is_empty()
        {
            return FinishOutcome::Failed;
        }
        let has_attention = self.unacknowledged_drift_count() > 0
            || self.firewall_countdown.is_some()
            || self.modules.iter().any(|m| {
                matches!(
                    m.status,
                    ModuleVisualStatus::NeedsAction
                        | ModuleVisualStatus::Warned
                        | ModuleVisualStatus::PendingRemoval
                        | ModuleVisualStatus::Blocked
                )
            })
            || self
                .notes
                .iter()
                .any(|n| matches!(n.kind, NoteKind::Action | NoteKind::Warning));
        if has_attention {
            FinishOutcome::Attention
        } else {
            FinishOutcome::Success
        }
    }

    /// Uppercase action-mode verb shown in finish headlines.
    pub fn finish_mode_verb(&self) -> &'static str {
        match self.mode {
            TuiMode::Plan => "PLAN",
            TuiMode::Status => "VERIFY",
            TuiMode::RepairFailed => "REPAIR",
            TuiMode::Apply | TuiMode::Setup => "APPLY",
        }
    }

    pub fn is_animating(&self) -> bool {
        self.is_running() || self.firewall_countdown.is_some() || self.finish_anim.is_some()
    }

    /// 30fps while animations are active; 250ms quiet poll when idle to keep SSH bandwidth minimal.
    pub fn poll_interval(&self) -> Duration {
        if self.is_animating() {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(250)
        }
    }

    pub fn prompt_timeout_warning_remaining(&self) -> Option<Duration> {
        if self.phase != RunPhase::Setup {
            return None;
        }
        let limit = self.prompt_timeout?;
        let remaining = limit.saturating_sub(self.idle_elapsed);
        if remaining <= PROMPT_WARNING_WINDOW {
            Some(remaining)
        } else {
            None
        }
    }

    pub fn reset_idle_timer(&mut self) {
        self.idle_elapsed = Duration::ZERO;
        self.prompt_timed_out = false;
    }

    pub fn tick(&mut self, dt: Duration) {
        if self.is_animating() {
            self.anim_frame = self.anim_frame.wrapping_add(1);
        }
        if let Some(ref mut fw) = self.firewall_countdown {
            fw.remaining = fw.remaining.saturating_sub(dt);
            let ceil_secs = fw.remaining.as_secs() + u64::from(fw.remaining.subsec_nanos() > 0);
            fw.seconds_remaining = ceil_secs;
            if fw.remaining.is_zero() {
                self.firewall_countdown = None;
            }
        }
        if let Some(ref mut anim) = self.finish_anim {
            anim.elapsed = anim.elapsed.saturating_add(dt);
            if anim.elapsed >= anim.duration {
                self.finish_anim = None;
            }
        }
        if self.is_running() {
            self.run_elapsed = self.run_elapsed.saturating_add(dt);
        } else if self.phase == RunPhase::Setup {
            self.idle_elapsed = self.idle_elapsed.saturating_add(dt);
            if let Some(limit) = self.prompt_timeout {
                if self.idle_elapsed >= limit {
                    self.prompt_timed_out = true;
                }
            }
        }
    }

    /// Synchronize an active firewall SSH confirmation countdown against `<state_dir>/firewall-pending`,
    /// `<state_dir>/firewall-deadline`, and `<state_dir>/firewall-result` so external confirmations
    /// or rollbacks update the TUI live.
    pub fn sync_firewall_state_from_dir(&mut self, state_dir: &Path, run_id: &str) {
        if self.firewall_countdown.is_none() {
            return;
        }
        let pending_path = state_dir.join("firewall-pending");
        if pending_path.is_file() {
            if let Ok(raw_deadline) = fs::read_to_string(state_dir.join("firewall-deadline")) {
                if let Ok(deadline_epoch) = raw_deadline.trim().parse::<u64>() {
                    let now_epoch = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let rem_secs = deadline_epoch.saturating_sub(now_epoch);
                    if let Some(ref mut fw) = self.firewall_countdown {
                        fw.deadline_epoch = Some(deadline_epoch);
                        let clamped = rem_secs.min(fw.total_seconds);
                        if fw.seconds_remaining.abs_diff(clamped) >= 1 {
                            fw.seconds_remaining = clamped;
                            fw.remaining = Duration::from_secs(clamped);
                        }
                    }
                }
            }
            return;
        }

        // `firewall-pending` was cleared externally (confirmed or rolled back).
        self.firewall_countdown = None;

        let Ok(result_content) = fs::read_to_string(state_dir.join("firewall-result")) else {
            return;
        };
        let mut parts = result_content.split_whitespace();
        let (Some(fw_run), Some(fw_outcome)) = (parts.next(), parts.next()) else {
            return;
        };
        if !run_id.is_empty() && fw_run != run_id {
            return;
        }

        let clear_confirm_notes = |notes: &mut Vec<NoteRecord>| {
            notes.retain(|n| {
                !(n.module == ModuleId::Ufw
                    && n.kind == NoteKind::Action
                    && (n.summary.to_ascii_lowercase().contains("confirm")
                        || n.message.to_ascii_lowercase().contains("confirm firewall")))
            });
        };

        match fw_outcome {
            "confirmed" => {
                clear_confirm_notes(&mut self.notes);
                let has_ufw_warning = self
                    .notes
                    .iter()
                    .any(|n| n.module == ModuleId::Ufw && n.kind == NoteKind::Warning);
                if let Some(entry) = self.modules.iter_mut().find(|m| m.id == ModuleId::Ufw) {
                    if entry.status != ModuleVisualStatus::Failed {
                        if has_ufw_warning {
                            entry.status = ModuleVisualStatus::Warned;
                            entry.detail =
                                "confirmed from a new session; see warnings below".to_string();
                        } else {
                            entry.status = ModuleVisualStatus::Ok;
                            entry.detail = "confirmed from a new session".to_string();
                        }
                    }
                }
                let msg = "Firewall changes confirmed from another SSH session.";
                self.set_banner(BannerTone::Ok, msg);
                self.push_system_log(Some(ModuleId::Ufw), LogLevel::Ok, msg);
            }
            "rolled_back" => {
                clear_confirm_notes(&mut self.notes);
                if let Some(entry) = self.modules.iter_mut().find(|m| m.id == ModuleId::Ufw) {
                    entry.status = ModuleVisualStatus::Failed;
                    entry.detail = "confirmation expired; previous firewall restored".to_string();
                }
                if !self.failed_modules.contains(&ModuleId::Ufw) {
                    self.failed_modules.push(ModuleId::Ufw);
                }
                self.exit_code = 1;
                if !self.is_running() {
                    self.phase = RunPhase::Failed;
                }
                let msg = "Firewall confirmation expired; previous rules restored.";
                self.set_banner(BannerTone::Err, msg);
                self.push_system_log(Some(ModuleId::Ufw), LogLevel::Fail, msg);
            }
            _ => {}
        }
    }

    pub fn selected_module(&self) -> &ModuleEntry {
        let idx = self
            .selected_module_idx
            .min(self.modules.len().saturating_sub(1));
        &self.modules[idx]
    }

    pub fn selected_module_id(&self) -> ModuleId {
        self.selected_module().id
    }

    pub fn unacknowledged_drift_count(&self) -> usize {
        self.drifts
            .iter()
            .filter(|d| d.resolution == DriftResolution::Unresolved)
            .count()
    }

    pub fn drifts_for_module(&self, module: ModuleId) -> Vec<&DriftEntry> {
        self.drifts.iter().filter(|d| d.module == module).collect()
    }

    pub fn can_accept_drift(&self) -> bool {
        !self.is_running()
            && self.phase != RunPhase::Setup
            && self.mode != TuiMode::Plan
            && self.last_run_mode != Some(RunMode::Plan)
            && (matches!(self.mode, TuiMode::Apply | TuiMode::RepairFailed)
                || (self.mode == TuiMode::Status && self.is_root))
    }

    pub fn can_accept_entry(&self, entry: &DriftEntry) -> bool {
        self.can_accept_drift()
            && entry.acceptable
            && entry.resolution != DriftResolution::AcceptedPersisted
    }

    pub fn can_restore_module(&self) -> bool {
        !self.is_running()
            && !self.mode.is_readonly()
            && self.phase != RunPhase::Setup
            && self.last_run_mode != Some(RunMode::Plan)
    }

    pub fn selected_drift_for_current_module(&self) -> Option<&DriftEntry> {
        let drifts = self.drifts_for_module(self.selected_module_id());
        if drifts.is_empty() {
            return None;
        }
        let idx = self.selected_drift_idx.min(drifts.len() - 1);
        Some(drifts[idx])
    }

    pub fn mark_drift_accepted(&mut self, module: ModuleId, key: &str) -> bool {
        let mut updated = false;
        for drift in &mut self.drifts {
            if drift.module == module
                && drift.key == key
                && drift.acceptable
                && drift.resolution != DriftResolution::AcceptedPersisted
            {
                drift.resolution = DriftResolution::AcceptedPersisted;
                updated = true;
            }
        }
        updated
    }

    pub fn has_unresolved_acceptable_drifts(&self, module: ModuleId) -> bool {
        self.drifts.iter().any(|d| {
            d.module == module && d.acceptable && d.resolution != DriftResolution::AcceptedPersisted
        })
    }

    pub fn is_showing_selected_drift(&self) -> bool {
        if self.is_running() || !self.inspector_collapse.is_expanded() || self.drift_view_dismissed
        {
            return false;
        }
        if self.drifts_for_module(self.selected_module_id()).is_empty() {
            return false;
        }
        self.drift_view_active || matches!(self.phase, RunPhase::Complete | RunPhase::Failed)
    }

    pub fn completed_modules_count(&self) -> (usize, usize) {
        let is_targeted = |m: &&ModuleEntry| !m.excluded && (m.enabled || m.removal_targeted);
        let total = self.modules.iter().filter(is_targeted).count();
        let done = self
            .modules
            .iter()
            .filter(|m| {
                is_targeted(m)
                    && (matches!(
                        m.status,
                        ModuleVisualStatus::Ok
                            | ModuleVisualStatus::Removed
                            | ModuleVisualStatus::Drift
                            | ModuleVisualStatus::Warned
                            | ModuleVisualStatus::NeedsAction
                            | ModuleVisualStatus::Failed
                            | ModuleVisualStatus::Blocked
                    ) || (m.status == ModuleVisualStatus::PendingRemoval
                        && m.elapsed_ms.is_some()))
            })
            .count();
        (done, total)
    }

    /// Percentage of targeted modules completed (`100` for an empty finished run).
    pub fn completion_percent(&self) -> u8 {
        let (done, total) = self.completed_modules_count();
        (done * 100)
            .checked_div(total)
            .map_or(if self.is_finished() { 100 } else { 0 }, |pct| {
                pct.min(100) as u8
            })
    }

    pub fn quick_options_for(&self, module: ModuleId) -> Vec<QuickOptionItem> {
        match module {
            ModuleId::Shell => vec![
                QuickOptionItem {
                    key: "1",
                    label: "default_shell",
                    value: self.config.shell.default_shell.clone(),
                    active: true,
                },
                QuickOptionItem {
                    key: "2",
                    label: "fisher",
                    value: on_off(self.config.shell.fisher).to_string(),
                    active: self.config.shell.fisher,
                },
                QuickOptionItem {
                    key: "3",
                    label: "tide",
                    value: on_off(self.config.shell.tide).to_string(),
                    active: self.config.shell.tide,
                },
                QuickOptionItem {
                    key: "4",
                    label: "zoxide",
                    value: on_off(self.config.shell.zoxide).to_string(),
                    active: self.config.shell.zoxide,
                },
                QuickOptionItem {
                    key: "5",
                    label: "direnv",
                    value: on_off(self.config.shell.direnv).to_string(),
                    active: self.config.shell.direnv,
                },
            ],
            ModuleId::Kernel => vec![QuickOptionItem {
                key: "1",
                label: "mitigations_off",
                value: on_off(self.config.kernel.mitigations_off).to_string(),
                active: self.config.kernel.mitigations_off,
            }],
            ModuleId::Ufw => vec![QuickOptionItem {
                key: "1",
                label: "ipv6",
                value: on_off(self.config.ufw.ipv6).to_string(),
                active: self.config.ufw.ipv6,
            }],
            ModuleId::Fail2ban => {
                let sshd_enabled = self
                    .config
                    .fail2ban
                    .jails
                    .get("sshd")
                    .is_some_and(|j| j.enabled);
                vec![QuickOptionItem {
                    key: "1",
                    label: "jails.sshd",
                    value: on_off(sshd_enabled).to_string(),
                    active: sshd_enabled,
                }]
            }
            ModuleId::GithubTools => vec![
                QuickOptionItem {
                    key: "1",
                    label: "gh",
                    value: on_off(self.config.github_tools.gh).to_string(),
                    active: self.config.github_tools.gh,
                },
                QuickOptionItem {
                    key: "2",
                    label: "act",
                    value: on_off(self.config.github_tools.act).to_string(),
                    active: self.config.github_tools.act,
                },
            ],
            _ => Vec::new(),
        }
    }

    pub fn toggle_quick_option(&mut self, module: ModuleId, idx: usize) -> bool {
        let changed = match (module, idx) {
            (ModuleId::Shell, 0) => {
                if self.config.shell.default_shell == "fish" {
                    self.config.shell.default_shell = "bash".to_string();
                    self.config.shell.fisher = false;
                    self.config.shell.tide = false;
                } else {
                    self.config.shell.default_shell = "fish".to_string();
                }
                true
            }
            (ModuleId::Shell, 1) => {
                if self.config.shell.fisher {
                    self.config.shell.fisher = false;
                    self.config.shell.tide = false;
                } else {
                    self.config.shell.fisher = true;
                    if self.config.shell.default_shell != "fish" {
                        self.config.shell.default_shell = "fish".to_string();
                    }
                }
                true
            }
            (ModuleId::Shell, 2) => {
                if self.config.shell.tide {
                    self.config.shell.tide = false;
                } else {
                    self.config.shell.tide = true;
                    self.config.shell.fisher = true;
                    if self.config.shell.default_shell != "fish" {
                        self.config.shell.default_shell = "fish".to_string();
                    }
                }
                true
            }
            (ModuleId::Shell, 3) => {
                self.config.shell.zoxide = !self.config.shell.zoxide;
                true
            }
            (ModuleId::Shell, 4) => {
                self.config.shell.direnv = !self.config.shell.direnv;
                true
            }
            (ModuleId::Kernel, 0) => {
                self.config.kernel.mitigations_off = !self.config.kernel.mitigations_off;
                true
            }
            (ModuleId::Ufw, 0) => {
                self.config.ufw.ipv6 = !self.config.ufw.ipv6;
                true
            }
            (ModuleId::Fail2ban, 0) => {
                let entry = self
                    .config
                    .fail2ban
                    .jails
                    .entry("sshd".to_string())
                    .or_default();
                entry.enabled = !entry.enabled;
                true
            }
            (ModuleId::GithubTools, 0) => {
                self.config.github_tools.gh = !self.config.github_tools.gh;
                true
            }
            (ModuleId::GithubTools, 1) => {
                self.config.github_tools.act = !self.config.github_tools.act;
                true
            }
            _ => false,
        };
        if changed {
            self.config_dirty = true;
            if !self.is_running()
                && (self.phase == RunPhase::Setup
                    || (self.mode == TuiMode::Plan && self.finish_summary.is_none()))
            {
                self.refresh_setup_statuses();
            }
        }
        changed
    }

    pub fn cycle_accounts_inline(&mut self) {
        if self.available_accounts.is_empty() {
            return;
        }
        let presets = self.account_presets();
        if presets.is_empty() {
            return;
        }
        self.account_cycle_index = (self.account_cycle_index + 1) % presets.len();
        if presets[self.account_cycle_index] == self.selected_users && presets.len() > 1 {
            self.account_cycle_index = (self.account_cycle_index + 1) % presets.len();
        }
        self.selected_users = presets[self.account_cycle_index].clone();
        self.config.users = self.selected_users.clone();
        self.config_dirty = true;
    }

    /// Toggle a specific target account during Setup, preserving `available_accounts`
    /// order and refusing to deselect the last remaining account.
    pub fn toggle_account_direct(&mut self, name: &str) -> bool {
        if !self.is_setup_editable() {
            return false;
        }
        if self.selected_users.iter().any(|u| u == name) {
            if self.selected_users.len() <= 1 {
                self.set_banner(
                    BannerTone::Info,
                    "At least one target account must stay selected",
                );
                return false;
            }
            self.selected_users.retain(|u| u != name);
        } else {
            if !self.available_accounts.is_empty()
                && !self.available_accounts.iter().any(|a| a.name == name)
            {
                return false;
            }
            let mut next: Vec<String> = self
                .available_accounts
                .iter()
                .filter(|a| a.name == name || self.selected_users.iter().any(|u| u == &a.name))
                .map(|a| a.name.clone())
                .collect();
            for existing in &self.selected_users {
                if !next.iter().any(|u| u == existing) {
                    next.push(existing.clone());
                }
            }
            if !next.iter().any(|u| u == name) {
                next.push(name.to_string());
            }
            self.selected_users = next;
        }
        self.config.users = self.selected_users.clone();
        self.config_dirty = true;
        true
    }

    fn account_presets(&self) -> Vec<Vec<String>> {
        let mut presets: Vec<Vec<String>> = Vec::new();
        let all_names: Vec<String> = self
            .available_accounts
            .iter()
            .map(|a| a.name.clone())
            .collect();
        let human_names: Vec<String> = self
            .available_accounts
            .iter()
            .filter(|a| a.uid >= 1000 && a.uid <= 60000)
            .map(|a| a.name.clone())
            .collect();

        for name in &human_names {
            let single = vec![name.clone()];
            if !presets.contains(&single) {
                presets.push(single);
            }
        }
        if human_names.len() > 1 && !presets.contains(&human_names) {
            presets.push(human_names);
        }
        if all_names.len() > 1 && !presets.contains(&all_names) {
            presets.push(all_names.clone());
        }
        if let Some(root) = all_names.iter().find(|n| n.as_str() == "root") {
            let single = vec![root.clone()];
            if !presets.contains(&single) {
                presets.push(single);
            }
        }
        if presets.is_empty() && !all_names.is_empty() {
            presets.push(all_names);
        }
        presets
    }

    pub fn format_apply_hint(&self) -> String {
        let mut parts = vec![
            "sudo".to_string(),
            self.executable.clone(),
            "apply".to_string(),
        ];
        if let Some(ref cfg) = self.config_path {
            parts.push("--config".to_string());
            parts.push(cfg.to_string_lossy().into_owned());
        }
        if !self.selected_users.is_empty() {
            parts.push("--user".to_string());
            parts.push(self.selected_users.join(","));
        }
        parts.join(" ")
    }

    pub fn format_restore_hint(&self, module: ModuleId) -> String {
        self.format_module_action_hint(module, "--restore-config")
    }

    pub fn format_accept_hint(&self, module: ModuleId) -> String {
        self.format_module_action_hint(module, "--accept-drift")
    }

    fn format_module_action_hint(&self, module: ModuleId, flag: &str) -> String {
        let mut parts = vec![
            "sudo".to_string(),
            self.executable.clone(),
            "apply".to_string(),
        ];
        if let Some(ref cfg) = self.config_path {
            parts.push("--config".to_string());
            parts.push(cfg.to_string_lossy().into_owned());
        }
        parts.push("--only".to_string());
        parts.push(module.as_str().to_string());
        parts.push(flag.to_string());
        parts.push("--no-upgrade".to_string());
        if !self.selected_users.is_empty() {
            parts.push("--user".to_string());
            parts.push(self.selected_users.join(","));
        }
        parts.join(" ")
    }

    pub fn reload_config(&mut self, config: Config) {
        let running = self.is_running();
        self.config = config;
        self.config_dirty = false;
        if !self.config.users.is_empty() {
            self.selected_users = self.config.users.clone();
        }
        if !running {
            self.refresh_setup_statuses();
        } else {
            for entry in &mut self.modules {
                entry.enabled = self.config.is_enabled(entry.id);
            }
            self.total_active = self
                .modules
                .iter()
                .filter(|m| m.enabled && !m.excluded)
                .count();
        }
    }

    pub fn prepare_for_run(&mut self, phase: RunPhase, only_override: Option<&[ModuleId]>) {
        self.phase = phase;
        match phase {
            RunPhase::Planning => self.last_run_mode = Some(RunMode::Plan),
            RunPhase::Verifying => self.last_run_mode = Some(RunMode::Status),
            RunPhase::Applying => self.last_run_mode = Some(RunMode::Apply),
            _ => {}
        }
        self.selected_drift_idx = 0;
        self.run_elapsed = Duration::ZERO;
        self.active_module = None;
        self.active_only_override = only_override.map(|targets| targets.to_vec());
        self.active_index = 0;
        self.current_step = None;
        self.progress = None;
        self.finish_summary = None;
        self.has_finished_run = false;
        self.finish_anim = None;
        self.finish_anim_triggered = false;
        self.drift_view_active = false;
        self.drift_view_dismissed = false;
        self.follow_active_module = true;
        self.banner = None;
        self.activity_collapse.on_run_started();

        match only_override {
            None => {
                self.partial_run_base_tally = None;
                self.drifts.clear();
                self.notes.clear();
                self.failed_modules.clear();
                self.tally = ToolTally::default();

                let protected = protected_apt_packages(&self.config);
                for entry in &mut self.modules {
                    let excluded = (!self.only.is_empty() && !self.only.contains(&entry.id))
                        || self.skip.contains(&entry.id);
                    entry.excluded = excluded;
                    entry.enabled = self.config.is_enabled(entry.id);
                    entry.elapsed_ms = None;
                    entry.progress_percent = None;
                    entry.detail.clear();
                    if phase == RunPhase::Planning {
                        entry.plan_lines.clear();
                    }
                    let pending_removal = !excluded
                        && !entry.enabled
                        && self.inventory.has_actionable_removal(
                            entry.id,
                            &self.config,
                            &protected,
                        );
                    entry.removal_targeted = pending_removal;
                    entry.status = if excluded {
                        ModuleVisualStatus::Excluded
                    } else if entry.enabled {
                        ModuleVisualStatus::Queued
                    } else if pending_removal {
                        ModuleVisualStatus::PendingRemoval
                    } else {
                        ModuleVisualStatus::Disabled
                    };
                }
                self.total_active = self
                    .modules
                    .iter()
                    .filter(|m| m.enabled && !m.excluded)
                    .count();
            }
            Some(targets) => {
                self.partial_run_base_tally = Some(self.tally);
                self.drifts.retain(|d| !targets.contains(&d.module));
                self.notes.retain(|n| !targets.contains(&n.module));
                self.failed_modules.retain(|m| !targets.contains(m));

                let protected = protected_apt_packages(&self.config);
                let mut active = 0usize;
                for entry in &mut self.modules {
                    if targets.contains(&entry.id) && !self.skip.contains(&entry.id) {
                        entry.enabled = self.config.is_enabled(entry.id);
                        entry.elapsed_ms = None;
                        entry.progress_percent = None;
                        entry.detail.clear();
                        if phase == RunPhase::Planning {
                            entry.plan_lines.clear();
                        }
                        if entry.enabled {
                            entry.removal_targeted = false;
                            entry.status = ModuleVisualStatus::Queued;
                            active += 1;
                        } else if self.inventory.has_actionable_removal(
                            entry.id,
                            &self.config,
                            &protected,
                        ) {
                            entry.removal_targeted = true;
                            entry.status = ModuleVisualStatus::PendingRemoval;
                        } else {
                            entry.removal_targeted = false;
                            entry.status = ModuleVisualStatus::Disabled;
                        }
                    }
                }
                self.total_active = active;
            }
        }
    }

    pub fn set_banner(&mut self, tone: BannerTone, message: impl Into<String>) {
        self.banner = Some(BannerNotice {
            tone,
            message: self.clean_text(&message.into()),
        });
    }

    pub fn push_system_log(&mut self, module: Option<ModuleId>, level: LogLevel, message: &str) {
        let clean = self.clean_text(message);
        let entry = ActivityEntry {
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            module,
            level,
            message: clean,
        };
        if self.activity_logs.len() >= MAX_ACTIVITY_ENTRIES {
            let drain = self.activity_logs.len() - MAX_ACTIVITY_ENTRIES + 1;
            self.activity_logs.drain(0..drain);
        }
        self.activity_logs.push(entry);
    }

    fn clean_text(&self, raw: &str) -> String {
        let stripped = strip_ansi(raw);
        self.redactor.redact_line(&stripped)
    }

    fn clean_drift_details(&self, details: &DriftDetails) -> DriftDetails {
        DriftDetails {
            fields: details
                .fields
                .iter()
                .map(|field| DriftField {
                    name: self.clean_text(&field.name),
                    expected: self.clean_text(&field.expected),
                    observed: self.clean_text(&field.observed),
                })
                .collect(),
            files: details
                .files
                .iter()
                .map(|file| DriftFileDiff {
                    path: self.clean_text(&file.path),
                    expected_status: self.clean_text(&file.expected_status),
                    observed_status: self.clean_text(&file.observed_status),
                    hunks: file
                        .hunks
                        .iter()
                        .map(|hunk| DiffHunk {
                            header: self.clean_text(&hunk.header),
                            lines: hunk
                                .lines
                                .iter()
                                .map(|line| match line {
                                    DiffLine::Context(s) => DiffLine::Context(self.clean_text(s)),
                                    DiffLine::Removed(s) => DiffLine::Removed(self.clean_text(s)),
                                    DiffLine::Added(s) => DiffLine::Added(self.clean_text(s)),
                                })
                                .collect(),
                        })
                        .collect(),
                    truncated: file.truncated,
                })
                .collect(),
            notes: details.notes.iter().map(|n| self.clean_text(n)).collect(),
        }
    }

    pub fn filtered_activity_indices(&self) -> Vec<usize> {
        if self.filter_text.is_empty() {
            return (0..self.activity_logs.len()).collect();
        }
        let needle = self.filter_text.to_ascii_lowercase();
        self.activity_logs
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let msg_match = entry.message.to_ascii_lowercase().contains(&needle);
                let mod_match = entry
                    .module
                    .is_some_and(|m| m.as_str().to_ascii_lowercase().contains(&needle));
                if msg_match || mod_match {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn apply_event(&mut self, event: &AppEvent) {
        match event {
            AppEvent::PhaseChanged { phase } => {
                self.activity_collapse.on_run_started();
                if self.phase != RunPhase::Stopping {
                    self.phase = match phase.as_str() {
                        "plan" => RunPhase::Planning,
                        "status" => RunPhase::Verifying,
                        _ => RunPhase::Applying,
                    };
                }
                self.push_system_log(None, LogLevel::Step, &format!("Phase: {phase}"));
            }
            AppEvent::ModuleStarted {
                module,
                index,
                total,
            } => {
                self.activity_collapse.on_run_started();
                if !self.is_running() {
                    self.phase = match self.mode {
                        TuiMode::Plan => RunPhase::Planning,
                        TuiMode::Status => RunPhase::Verifying,
                        TuiMode::Setup | TuiMode::Apply | TuiMode::RepairFailed => {
                            RunPhase::Applying
                        }
                    };
                }
                self.active_module = Some(*module);
                self.active_index = *index;
                self.total_active = *total;
                self.current_step = None;
                self.progress = None;
                if let Some((idx, entry)) = self
                    .modules
                    .iter_mut()
                    .enumerate()
                    .find(|(_, m)| m.id == *module)
                {
                    if entry.enabled {
                        entry.removal_targeted = false;
                    } else if !entry.excluded {
                        entry.removal_targeted = true;
                    }
                    entry.status = ModuleVisualStatus::Running;
                    entry.progress_percent = None;
                    if self.follow_active_module {
                        self.selected_module_idx = idx;
                        self.drift_view_dismissed = false;
                    }
                }
                self.push_system_log(
                    Some(*module),
                    LogLevel::Step,
                    &format!("Starting {module} [{index}/{total}]"),
                );
            }
            AppEvent::ModuleFinished {
                module,
                outcome,
                detail,
                elapsed_ms,
            } => {
                let clean_detail = self.clean_text(detail);
                let has_drift = self.drifts.iter().any(|d| d.module == *module);
                let visual = match outcome.as_str() {
                    "ok" => {
                        if has_drift {
                            ModuleVisualStatus::Drift
                        } else {
                            ModuleVisualStatus::Ok
                        }
                    }
                    "warned" => {
                        if has_drift || clean_detail.to_ascii_lowercase().contains("drift") {
                            ModuleVisualStatus::Drift
                        } else {
                            ModuleVisualStatus::Warned
                        }
                    }
                    "needs_action" => ModuleVisualStatus::NeedsAction,
                    "failed" => ModuleVisualStatus::Failed,
                    "skipped" => ModuleVisualStatus::Disabled,
                    "pending_removal" => ModuleVisualStatus::PendingRemoval,
                    "removed" => ModuleVisualStatus::Removed,
                    "not_run" => {
                        if clean_detail.to_ascii_lowercase().contains("blocked") {
                            ModuleVisualStatus::Blocked
                        } else {
                            ModuleVisualStatus::NotRun
                        }
                    }
                    _ => ModuleVisualStatus::Ok,
                };
                if let Some(entry) = self.modules.iter_mut().find(|m| m.id == *module) {
                    if outcome.as_str() == "skipped" {
                        if !entry.enabled {
                            entry.removal_targeted = false;
                        }
                    } else if entry.enabled {
                        entry.removal_targeted = false;
                    } else if !entry.excluded {
                        entry.removal_targeted = true;
                    }
                    entry.status = visual;
                    entry.detail = clean_detail.clone();
                    entry.elapsed_ms = Some(*elapsed_ms);
                    entry.progress_percent = None;
                }
                if self.active_module == Some(*module) {
                    self.active_module = None;
                    self.progress = None;
                }
                let level = match visual {
                    ModuleVisualStatus::Failed => LogLevel::Fail,
                    ModuleVisualStatus::Warned
                    | ModuleVisualStatus::Drift
                    | ModuleVisualStatus::NeedsAction
                    | ModuleVisualStatus::Blocked
                    | ModuleVisualStatus::PendingRemoval => LogLevel::Warn,
                    ModuleVisualStatus::Removed => LogLevel::Removed,
                    ModuleVisualStatus::Disabled | ModuleVisualStatus::Excluded => LogLevel::Skip,
                    _ => LogLevel::Ok,
                };
                let secs = elapsed_ms / 1000;
                let msg = if clean_detail.is_empty() {
                    format!("{module}: {outcome} ({secs}s)")
                } else {
                    format!("{module}: {outcome} — {clean_detail} ({secs}s)")
                };
                self.push_system_log(Some(*module), level, &msg);
            }
            AppEvent::Step { module, message } => {
                let clean = self.clean_text(message);
                self.current_step = Some((*module, clean.clone()));
                self.push_system_log(*module, LogLevel::Step, &clean);
            }
            AppEvent::Progress { module, update } => {
                let clean_label = self.clean_text(&update.label);
                let target_mod = (*module).or(self.active_module);
                if let (Some(mid), Some(pct)) = (target_mod, update.percent) {
                    if let Some(entry) = self.modules.iter_mut().find(|m| m.id == mid) {
                        entry.progress_percent = Some(pct.min(100));
                    }
                }
                self.progress = Some(ProgressState {
                    module: target_mod,
                    phase: update.phase.as_deref().map(|p| self.clean_text(p)),
                    label: clean_label,
                    percent: update.percent.map(|p| p.min(100)),
                    bytes_done: update.bytes_done,
                    bytes_total: update.bytes_total,
                    bytes_per_sec: update.bytes_per_sec,
                    eta_seconds: update.eta_seconds,
                });
            }
            AppEvent::LogLine {
                module,
                level,
                message,
            } => {
                let clean = self.clean_text(message);
                match level {
                    LogLevel::Installed => self.tally.installed += 1,
                    LogLevel::Upgraded => self.tally.upgraded += 1,
                    LogLevel::Removed => self.tally.removed += 1,
                    LogLevel::Current => self.tally.current += 1,
                    _ => {}
                }
                if self.phase == RunPhase::Planning {
                    if let Some(mid) = module {
                        if let Some(entry) = self.modules.iter_mut().find(|m| m.id == *mid) {
                            if entry.plan_lines.len() < 40 {
                                entry.plan_lines.push(clean.clone());
                            }
                        }
                    }
                }
                self.push_system_log(*module, *level, &clean);
            }
            AppEvent::Note {
                module,
                kind,
                summary,
                message,
            } => {
                let clean_summary = self.clean_text(summary);
                let clean_msg = self.clean_text(message);
                if let Some(mid) = module {
                    let record = NoteRecord {
                        kind: *kind,
                        module: *mid,
                        summary: clean_summary,
                        message: clean_msg.clone(),
                    };
                    if !self.notes.contains(&record) {
                        self.notes.push(record);
                    }
                }
                let level = match kind {
                    NoteKind::Action | NoteKind::Warning => LogLevel::Warn,
                    NoteKind::Info | NoteKind::Session => LogLevel::Info,
                };
                self.push_system_log(*module, level, &clean_msg);
            }
            AppEvent::ReconcileDiff {
                module,
                key,
                resource,
                expected,
                observed,
                reason,
                acceptable,
                details,
            } => {
                let clean_resource = self.clean_text(resource);
                let clean_expected = self.clean_text(expected);
                let clean_observed = self.clean_text(observed);
                let clean_reason = self.clean_text(reason);
                let clean_details = self.clean_drift_details(details);
                let baseline_status = classify_baseline_status(&clean_reason);
                if let Some(existing) = self
                    .drifts
                    .iter_mut()
                    .find(|d| d.module == *module && d.key == *key)
                {
                    existing.resource = clean_resource.clone();
                    existing.expected = clean_expected;
                    existing.observed = clean_observed;
                    existing.raw_expected = expected.clone();
                    existing.raw_observed = observed.clone();
                    existing.reason = clean_reason.clone();
                    existing.baseline_status = baseline_status;
                    existing.acceptable = *acceptable;
                    existing.details = clean_details;
                    existing.resolution = DriftResolution::Unresolved;
                } else {
                    self.drifts.push(DriftEntry {
                        module: *module,
                        key: key.clone(),
                        resource: clean_resource.clone(),
                        expected: clean_expected,
                        observed: clean_observed,
                        raw_expected: expected.clone(),
                        raw_observed: observed.clone(),
                        reason: clean_reason.clone(),
                        baseline_status,
                        acceptable: *acceptable,
                        details: clean_details,
                        resolution: DriftResolution::Unresolved,
                    });
                }
                if let Some(entry) = self.modules.iter_mut().find(|m| m.id == *module) {
                    if entry.status != ModuleVisualStatus::Failed {
                        entry.status = ModuleVisualStatus::Drift;
                    }
                }
                self.push_system_log(
                    Some(*module),
                    LogLevel::Warn,
                    &format!("Drift on {clean_resource}: {clean_reason}"),
                );
            }
            AppEvent::FirewallCountdown {
                seconds_remaining,
                total_seconds,
            } => {
                if *seconds_remaining == 0 {
                    self.firewall_countdown = None;
                } else {
                    self.firewall_countdown = Some(FirewallCountdownState::new(
                        *seconds_remaining,
                        *total_seconds,
                    ));
                }
            }
            AppEvent::Finished { exit_code, summary } => {
                let clean = self.clean_text(summary);
                let was_stopping = self.phase == RunPhase::Stopping;
                let was_setup_plan =
                    self.mode == TuiMode::Setup && self.phase == RunPhase::Planning;
                self.exit_code = *exit_code;
                self.finish_summary = Some(clean.clone());
                self.active_module = None;
                self.progress = None;
                if !was_stopping {
                    if was_setup_plan {
                        self.phase = RunPhase::Setup;
                        self.idle_elapsed = Duration::ZERO;
                    } else {
                        self.phase = if *exit_code == 0 {
                            RunPhase::Complete
                        } else {
                            RunPhase::Failed
                        };
                        self.has_finished_run = true;
                    }
                    self.trigger_finish_animation(was_setup_plan);
                }
                self.push_system_log(
                    None,
                    if *exit_code == 0 {
                        LogLevel::Ok
                    } else {
                        LogLevel::Fail
                    },
                    &clean,
                );
            }
        }
    }

    pub fn apply_summary(&mut self, summary: &RunSummary) {
        let was_stopping = self.phase == RunPhase::Stopping;
        self.last_run_mode = Some(summary.mode);
        let targets = self.active_only_override.take();
        let base_tally = self.partial_run_base_tally.take();
        self.run_elapsed = Duration::from_millis(summary.elapsed_ms);

        let firewall_still_pending = summary
            .modules
            .iter()
            .any(|r| r.module == ModuleId::Ufw && r.status == ModuleStatus::NeedsAction)
            || summary.notes.iter().any(|n| {
                n.module == ModuleId::Ufw
                    && n.kind == NoteKind::Action
                    && (n.summary.to_ascii_lowercase().contains("confirm")
                        || n.message.to_ascii_lowercase().contains("confirm firewall"))
            });
        if !firewall_still_pending && targets.as_ref().is_none_or(|t| t.contains(&ModuleId::Ufw)) {
            self.firewall_countdown = None;
        }

        if let Some(ref targeted) = targets {
            let base = base_tally.unwrap_or(self.tally);
            self.tally = ToolTally {
                installed: base.installed + summary.tally.installed,
                upgraded: base.upgraded + summary.tally.upgraded,
                removed: base.removed + summary.tally.removed,
                current: base.current + summary.tally.current,
            };
            self.notes.retain(|n| !targeted.contains(&n.module));
            for note in &summary.notes {
                if targeted.contains(&note.module) && !self.notes.contains(note) {
                    self.notes.push(note.clone());
                }
            }
            self.failed_modules.retain(|m| !targeted.contains(m));
            for &failed in &summary.failed_modules {
                if targeted.contains(&failed) && !self.failed_modules.contains(&failed) {
                    self.failed_modules.push(failed);
                }
            }
            self.exit_code = if summary.exit_code != 0 {
                summary.exit_code
            } else if !self.failed_modules.is_empty() {
                1
            } else {
                0
            };
        } else {
            self.exit_code = summary.exit_code;
            self.tally = summary.tally;
            self.notes = summary.notes.clone();
            self.failed_modules = summary.failed_modules.clone();
        }

        for rec in &summary.modules {
            if let Some(ref targeted) = targets {
                if !targeted.contains(&rec.module) {
                    continue;
                }
            }
            let clean_detail = self.clean_text(&rec.detail);
            let has_drift = self.drifts.iter().any(|d| d.module == rec.module);
            if let Some(entry) = self.modules.iter_mut().find(|m| m.id == rec.module) {
                if rec.status == ModuleStatus::Skipped {
                    if !entry.enabled {
                        entry.removal_targeted = false;
                    }
                } else if entry.enabled {
                    entry.removal_targeted = false;
                } else if !entry.excluded {
                    entry.removal_targeted = true;
                }
                entry.detail = clean_detail;
                entry.elapsed_ms = Some(rec.elapsed_ms);
                entry.last_outcome = rec.last_outcome.clone();
                entry.progress_percent = None;
                entry.status = match rec.status {
                    ModuleStatus::Ok => {
                        if has_drift {
                            ModuleVisualStatus::Drift
                        } else {
                            ModuleVisualStatus::Ok
                        }
                    }
                    ModuleStatus::Warned => {
                        if has_drift {
                            ModuleVisualStatus::Drift
                        } else {
                            ModuleVisualStatus::Warned
                        }
                    }
                    ModuleStatus::NeedsAction => ModuleVisualStatus::NeedsAction,
                    ModuleStatus::Failed => ModuleVisualStatus::Failed,
                    ModuleStatus::Skipped => {
                        if entry.excluded {
                            ModuleVisualStatus::Excluded
                        } else {
                            ModuleVisualStatus::Disabled
                        }
                    }
                    ModuleStatus::NotRun => {
                        if entry.detail.to_ascii_lowercase().contains("blocked") {
                            ModuleVisualStatus::Blocked
                        } else {
                            ModuleVisualStatus::NotRun
                        }
                    }
                    ModuleStatus::PendingRemoval => ModuleVisualStatus::PendingRemoval,
                    ModuleStatus::Removed => ModuleVisualStatus::Removed,
                };
            }
        }
        let is_setup_plan = self.mode == TuiMode::Setup && summary.mode == RunMode::Plan;
        if !was_stopping {
            if is_setup_plan {
                self.phase = RunPhase::Setup;
                self.idle_elapsed = Duration::ZERO;
            } else {
                self.phase = if self.exit_code == 0 {
                    RunPhase::Complete
                } else {
                    RunPhase::Failed
                };
                self.has_finished_run = true;
            }
            self.trigger_finish_animation(is_setup_plan);
        }
    }

    /// Apply an unexpected worker error, transitioning the state to a finished failure
    /// (unless stopping) so finished chrome, the one-shot animation, and the post-exit
    /// shell recap all reflect the failure consistently.
    pub fn apply_worker_error(&mut self, msg: &str) {
        let was_stopping = self.phase == RunPhase::Stopping;
        self.active_only_override = None;
        self.partial_run_base_tally = None;
        self.active_module = None;
        self.progress = None;
        self.exit_code = 1;
        if !was_stopping {
            self.phase = RunPhase::Failed;
            self.has_finished_run = true;
            self.trigger_finish_animation(false);
        }
        self.set_banner(BannerTone::Err, msg);
        self.push_system_log(None, LogLevel::Fail, msg);
    }

    fn trigger_finish_animation(&mut self, is_setup_plan: bool) {
        let outcome = self.finish_outcome();
        if let Some(ref mut anim) = self.finish_anim {
            anim.outcome = outcome;
        } else if !self.finish_anim_triggered {
            self.finish_anim_triggered = true;
            self.finish_anim = Some(FinishAnimation {
                elapsed: Duration::ZERO,
                duration: if is_setup_plan {
                    SETUP_PLAN_ANIM_DURATION
                } else {
                    FINISH_ANIM_DURATION
                },
                outcome,
                is_setup_plan,
            });
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> UserAction {
        // Any keypress resets idle prompt timeout during Setup.
        self.idle_elapsed = Duration::ZERO;

        // Global Ctrl+C handling.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.is_running() {
                return self.action_cancel_run();
            }
            return self.action_quit();
        }

        // Inline activity log filter editing captures character keys cleanly.
        if self.filter_input_active {
            match key.code {
                KeyCode::Esc => self.clear_filter(),
                KeyCode::Enter => {
                    self.filter_input_active = false;
                }
                KeyCode::Backspace => {
                    self.filter_text.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_text.push(c);
                }
                _ => {}
            }
            return UserAction::None;
        }

        match key.code {
            KeyCode::Char('q') => return self.action_quit(),
            KeyCode::Char('i') => self.toggle_inspector_collapse(),
            KeyCode::Char('l') => self.toggle_activity_collapse(),
            KeyCode::Char('m') => {
                self.show_compact_modules_overlay = !self.show_compact_modules_overlay;
            }
            KeyCode::Char('M') => return self.toggle_mouse_capture(),
            KeyCode::Esc => {
                if self.show_compact_modules_overlay {
                    self.show_compact_modules_overlay = false;
                } else if !self.filter_text.is_empty() {
                    self.filter_text.clear();
                } else if self.is_showing_selected_drift() {
                    self.drift_view_active = false;
                    self.drift_view_dismissed = true;
                }
            }
            KeyCode::Tab => {
                self.cycle_focus(true);
            }
            KeyCode::BackTab => {
                self.cycle_focus(false);
            }
            KeyCode::Char('/') => self.start_filter_input(),
            KeyCode::Char('f') => self.toggle_activity_follow(),
            KeyCode::Up => self.handle_up(),
            KeyCode::Down => self.handle_down(),
            KeyCode::PageUp => {
                if self.focus == FocusPane::ActivityLog {
                    self.scroll_activity_up(10);
                } else if self.focus == FocusPane::Inspector {
                    self.inspector_scroll = self.inspector_scroll.saturating_sub(6);
                }
            }
            KeyCode::PageDown => {
                if self.focus == FocusPane::ActivityLog {
                    self.scroll_activity_down(10);
                } else if self.focus == FocusPane::Inspector {
                    let max_scroll = self.last_inspector_max_scroll.get();
                    self.inspector_scroll = self.inspector_scroll.saturating_add(6).min(max_scroll);
                }
            }
            KeyCode::Home => {
                if self.focus == FocusPane::ActivityLog {
                    self.activity_follow = false;
                    self.activity_scroll = 0;
                } else if self.focus == FocusPane::Inspector {
                    self.inspector_scroll = 0;
                }
            }
            KeyCode::End => {
                if self.focus == FocusPane::ActivityLog {
                    self.activity_follow = true;
                    self.activity_scroll = self.filtered_activity_indices().len();
                }
            }
            KeyCode::Left => {
                let count = self.quick_options_for(self.selected_module_id()).len();
                if count > 0 {
                    self.selected_option_idx = (self.selected_option_idx + count - 1) % count;
                }
            }
            KeyCode::Right => {
                let count = self.quick_options_for(self.selected_module_id()).len();
                if count > 0 {
                    self.selected_option_idx = (self.selected_option_idx + 1) % count;
                }
            }
            KeyCode::Char('j') => self.handle_down(),
            KeyCode::Char('k') => {
                if (self.focus == FocusPane::Inspector
                    || self.drift_view_active
                    || self.is_showing_selected_drift())
                    && self.acknowledge_selected_drift_session_only()
                {
                    return UserAction::None;
                }
                self.handle_up();
            }
            KeyCode::Char(' ') => {
                if !self.is_running()
                    && (self.phase == RunPhase::Setup || self.mode == TuiMode::Plan)
                {
                    self.toggle_module_at(self.selected_module_idx);
                }
            }
            KeyCode::Char('u') => {
                if self.is_setup_editable() {
                    self.cycle_accounts_inline();
                }
            }
            KeyCode::Char('o') => {
                if !self.is_running()
                    && (self.phase == RunPhase::Setup || self.mode == TuiMode::Plan)
                {
                    let mid = self.selected_module_id();
                    let count = self.quick_options_for(mid).len();
                    if count > 0 {
                        let opt_idx = self.selected_option_idx % count;
                        self.toggle_quick_option(mid, opt_idx);
                    }
                }
            }
            KeyCode::Char(c @ '1'..='5') => {
                if !self.is_running()
                    && (self.phase == RunPhase::Setup || self.mode == TuiMode::Plan)
                {
                    let opt_idx = (c as usize) - ('1' as usize);
                    let mid = self.selected_module_id();
                    if opt_idx < self.quick_options_for(mid).len() {
                        self.selected_option_idx = opt_idx;
                        self.toggle_quick_option(mid, opt_idx);
                    }
                }
            }
            KeyCode::Char('d') => {
                self.focus_drift_diff();
            }
            KeyCode::Char('[') => {
                self.step_drift_selection(false);
            }
            KeyCode::Char(']') => {
                self.step_drift_selection(true);
            }
            KeyCode::Char('a') => {
                if self.is_showing_selected_drift() {
                    return self.action_accept_drift();
                }
            }
            KeyCode::Char('A') => {
                if self.is_showing_selected_drift() {
                    return self.action_accept_module_drifts();
                }
            }
            KeyCode::Char('p') => return self.action_run_plan(),
            KeyCode::Enter => return self.action_save_and_apply(),
            KeyCode::Char('r') => return self.action_restore_module(),
            KeyCode::Char('R') => return self.action_repair_failed(),
            KeyCode::Char('e') => return self.action_open_editor(),
            _ => {}
        }

        UserAction::None
    }

    /// Dispatch a terminal mouse event using the current wall-clock time for double-click detection.
    pub fn handle_mouse(&mut self, ev: MouseEvent) -> UserAction {
        self.handle_mouse_at(ev, Instant::now())
    }

    /// Dispatch a terminal mouse event with an explicit timestamp for deterministic double-click tests.
    pub fn handle_mouse_at(&mut self, ev: MouseEvent, now: Instant) -> UserAction {
        match ev.kind {
            MouseEventKind::Moved
            | MouseEventKind::Drag(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => return UserAction::None,
            MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {}
        }

        self.idle_elapsed = Duration::ZERO;

        match ev.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let scroll_up = matches!(ev.kind, MouseEventKind::ScrollUp);
                let areas = self.hit_map.borrow().areas.clone();
                if let Some(areas) = areas {
                    if let Some(overlay) = areas.modules_overlay {
                        if rect_contains(overlay, ev.column, ev.row) {
                            self.step_module_clamped(scroll_up);
                        }
                    } else if areas
                        .modules_rail
                        .is_some_and(|rail| rect_contains(rail, ev.column, ev.row))
                    {
                        self.step_module_clamped(scroll_up);
                    } else if rect_contains(areas.activity_log, ev.column, ev.row)
                        && self.activity_collapse.is_expanded()
                    {
                        if scroll_up {
                            self.scroll_activity_up(3);
                        } else {
                            self.scroll_activity_down(3);
                        }
                    } else if rect_contains(areas.inspector, ev.column, ev.row)
                        && self.inspector_collapse.is_expanded()
                    {
                        let max_scroll = self.last_inspector_max_scroll.get();
                        self.inspector_scroll = if scroll_up {
                            self.inspector_scroll.min(max_scroll).saturating_sub(3)
                        } else {
                            self.inspector_scroll.saturating_add(3).min(max_scroll)
                        };
                    }
                }
                UserAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let target = self.hit_map.borrow().hit_test(ev.column, ev.row).cloned();
                if self.filter_input_active && !matches!(target, Some(HitTarget::FocusFilterInput))
                {
                    self.filter_input_active = false;
                }
                if !matches!(target, Some(HitTarget::ModuleRow { .. })) {
                    self.last_module_click = None;
                }
                let Some(target) = target else {
                    return UserAction::None;
                };
                match target {
                    HitTarget::DismissOverlay => {
                        self.show_compact_modules_overlay = false;
                        UserAction::None
                    }
                    HitTarget::FocusPane(pane) => {
                        let expanded = match pane {
                            FocusPane::Modules => true,
                            FocusPane::Inspector => self.inspector_collapse.is_expanded(),
                            FocusPane::ActivityLog => self.activity_collapse.is_expanded(),
                        };
                        if expanded {
                            self.focus = pane;
                        }
                        UserAction::None
                    }
                    HitTarget::ToggleInspectorCollapse => {
                        self.toggle_inspector_collapse();
                        UserAction::None
                    }
                    HitTarget::ToggleActivityCollapse => {
                        self.toggle_activity_collapse();
                        UserAction::None
                    }
                    HitTarget::ToggleActivityFollow => {
                        self.toggle_activity_follow();
                        UserAction::None
                    }
                    HitTarget::ToggleModulesOverlay => {
                        self.show_compact_modules_overlay = !self.show_compact_modules_overlay;
                        UserAction::None
                    }
                    HitTarget::FocusFilterInput => {
                        self.start_filter_input();
                        UserAction::None
                    }
                    HitTarget::ClearFilter => {
                        self.clear_filter();
                        UserAction::None
                    }
                    HitTarget::ModuleRow { index } => {
                        if index >= self.modules.len() {
                            self.last_module_click = None;
                            return UserAction::None;
                        }
                        self.focus = FocusPane::Modules;
                        self.follow_active_module = false;
                        let is_double = matches!(
                            self.last_module_click,
                            Some((prev_at, prev_idx))
                                if prev_idx == index
                                    && now
                                        .checked_duration_since(prev_at)
                                        .is_some_and(|d| d <= DOUBLE_CLICK_WINDOW)
                        );
                        if is_double {
                            self.last_module_click = None;
                            self.select_module_index(index);
                            self.toggle_module_enabled_setup_only(index);
                        } else {
                            self.last_module_click = Some((now, index));
                            self.select_module_index(index);
                        }
                        UserAction::None
                    }
                    HitTarget::CycleAccounts => {
                        if self.is_setup_editable() {
                            self.cycle_accounts_inline();
                        }
                        UserAction::None
                    }
                    HitTarget::ToggleAccount(name) => {
                        self.toggle_account_direct(&name);
                        UserAction::None
                    }
                    HitTarget::ToggleSelectedModule => {
                        self.toggle_module_enabled_setup_only(self.selected_module_idx);
                        UserAction::None
                    }
                    HitTarget::ToggleQuickOption(opt_idx) => {
                        self.toggle_quick_option_setup_only(opt_idx);
                        UserAction::None
                    }
                    HitTarget::SelectDriftResource(index) => {
                        self.select_drift_resource(index);
                        UserAction::None
                    }
                    HitTarget::ShowSummary => {
                        self.drift_view_active = false;
                        self.drift_view_dismissed = true;
                        UserAction::None
                    }
                    HitTarget::TriggerKey(action) => self.trigger_key_action(action),
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.last_module_click = None;
                let target = self.hit_map.borrow().hit_test(ev.column, ev.row).cloned();
                if self.filter_input_active && !matches!(target, Some(HitTarget::FocusFilterInput))
                {
                    self.filter_input_active = false;
                }
                if let Some(HitTarget::ModuleRow { index }) = target {
                    if index < self.modules.len() {
                        self.focus = FocusPane::Modules;
                        self.follow_active_module = false;
                        self.select_module_index(index);
                        self.toggle_module_enabled_setup_only(index);
                    }
                }
                UserAction::None
            }
            _ => UserAction::None,
        }
    }

    fn is_setup_editable(&self) -> bool {
        !self.is_running() && !self.mode.is_readonly() && self.phase == RunPhase::Setup
    }

    fn toggle_inspector_collapse(&mut self) {
        self.inspector_collapse.toggle_manual();
        if !self.inspector_collapse.is_expanded() && self.focus == FocusPane::Inspector {
            self.focus = FocusPane::Modules;
        }
    }

    fn toggle_activity_collapse(&mut self) {
        self.activity_collapse.toggle_manual();
        if !self.activity_collapse.is_expanded() && self.focus == FocusPane::ActivityLog {
            self.focus = FocusPane::Modules;
        }
    }

    fn toggle_activity_follow(&mut self) {
        self.activity_follow = !self.activity_follow;
        if self.activity_follow {
            self.activity_scroll = self.filtered_activity_indices().len();
        }
    }

    fn toggle_mouse_capture(&mut self) -> UserAction {
        self.mouse_enabled = !self.mouse_enabled;
        let msg = if self.mouse_enabled {
            "Mouse capture enabled (press M to pause for text selection)"
        } else {
            "Mouse capture paused — drag to select text (press M to re-enable)"
        };
        self.set_banner(BannerTone::Info, msg);
        UserAction::SetMouseCapture(self.mouse_enabled)
    }

    fn start_filter_input(&mut self) {
        if !self.activity_collapse.is_expanded() {
            self.activity_collapse = CollapseState::PinnedExpanded;
        }
        self.focus = FocusPane::ActivityLog;
        self.filter_input_active = true;
    }

    fn clear_filter(&mut self) {
        self.filter_text.clear();
        self.filter_input_active = false;
        self.activity_follow = true;
    }

    fn select_module_index(&mut self, index: usize) {
        if index >= self.modules.len() {
            return;
        }
        if self.selected_module_idx != index {
            self.selected_module_idx = index;
            self.selected_drift_idx = 0;
            self.selected_option_idx = 0;
            self.inspector_scroll = 0;
            self.drift_view_dismissed = false;
        }
    }

    fn step_module_clamped(&mut self, up: bool) {
        if self.modules.is_empty() {
            return;
        }
        self.follow_active_module = false;
        let next = if up {
            self.selected_module_idx.saturating_sub(1)
        } else {
            self.selected_module_idx
                .saturating_add(1)
                .min(self.modules.len() - 1)
        };
        self.select_module_index(next);
    }

    fn toggle_module_at(&mut self, idx: usize) {
        let toggled = if let Some(entry) = self.modules.get_mut(idx) {
            if !entry.excluded {
                entry.enabled = !entry.enabled;
                self.config.set_enabled(entry.id, entry.enabled);
                true
            } else {
                false
            }
        } else {
            false
        };
        if toggled {
            self.config_dirty = true;
            self.refresh_setup_statuses();
        }
    }

    fn toggle_module_enabled_setup_only(&mut self, idx: usize) {
        if self.is_setup_editable() {
            self.toggle_module_at(idx);
        }
    }

    fn toggle_quick_option_setup_only(&mut self, opt_idx: usize) {
        if self.is_setup_editable() {
            let mid = self.selected_module_id();
            if opt_idx < self.quick_options_for(mid).len() {
                self.selected_option_idx = opt_idx;
                self.toggle_quick_option(mid, opt_idx);
            }
        }
    }

    fn action_cancel_run(&mut self) -> UserAction {
        if !self.is_running() {
            return UserAction::None;
        }
        self.phase = RunPhase::Stopping;
        self.push_system_log(None, LogLevel::Warn, "Stopping — cleaning up active work…");
        UserAction::CancelRun
    }

    fn action_quit(&self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        UserAction::Quit(if self.phase == RunPhase::Setup {
            0
        } else {
            self.exit_code
        })
    }

    fn action_run_plan(&self) -> UserAction {
        if self.is_running() {
            UserAction::None
        } else {
            UserAction::RunPlan
        }
    }

    fn action_save_and_apply(&mut self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        if self.mode.is_readonly() {
            let hint = self.format_apply_hint();
            self.set_banner(
                BannerTone::Warn,
                format!("Read-only mode — apply changes with: {hint}"),
            );
            return UserAction::None;
        }
        if self.phase == RunPhase::Setup {
            return UserAction::SaveAndApply;
        }
        UserAction::None
    }

    fn step_drift_selection(&mut self, forward: bool) {
        if !self.is_showing_selected_drift() {
            return;
        }
        let count = self.drifts_for_module(self.selected_module_id()).len();
        if count == 0 {
            return;
        }
        let current = self.selected_drift_idx.min(count - 1);
        self.selected_drift_idx = if forward {
            (current + 1) % count
        } else {
            (current + count - 1) % count
        };
        self.inspector_scroll = 0;
    }

    fn select_drift_resource(&mut self, index: usize) {
        let count = self.drifts_for_module(self.selected_module_id()).len();
        if index < count {
            self.selected_drift_idx = index;
            self.inspector_scroll = 0;
        }
    }

    fn action_accept_drift(&mut self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        let Some(entry) = self
            .selected_drift_for_current_module()
            .map(|e| (e.module, e.key.clone(), e.acceptable, e.resolution))
        else {
            return UserAction::None;
        };
        let (module, key, acceptable, resolution) = entry;
        if !acceptable {
            self.set_banner(
                BannerTone::Info,
                "Removal drift cannot be accepted — re-enable the module to keep it, or press r / pass --restore-config to remove it",
            );
            return UserAction::None;
        }
        if resolution == DriftResolution::AcceptedPersisted {
            return UserAction::None;
        }
        if self.can_accept_drift() {
            return UserAction::AcceptDrift { module, key };
        }
        self.set_accept_blocked_banner(module);
        UserAction::None
    }

    fn action_accept_module_drifts(&mut self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        let module = self.selected_module_id();
        let drifts = self.drifts_for_module(module);
        if drifts.is_empty() {
            return UserAction::None;
        }
        let has_acceptable_pending = drifts
            .iter()
            .any(|d| d.acceptable && d.resolution != DriftResolution::AcceptedPersisted);
        let has_unacceptable = drifts.iter().any(|d| !d.acceptable);
        if !has_acceptable_pending {
            if has_unacceptable {
                self.set_banner(
                    BannerTone::Info,
                    "Removal drift cannot be accepted — re-enable the module to keep it, or press r / pass --restore-config to remove it",
                );
            }
            return UserAction::None;
        }
        if self.can_accept_drift() {
            return UserAction::AcceptModuleDrifts(module);
        }
        self.set_accept_blocked_banner(module);
        UserAction::None
    }

    fn set_accept_blocked_banner(&mut self, module: ModuleId) {
        let hint = self.format_accept_hint(module);
        if self.mode == TuiMode::Status && !self.is_root {
            self.set_banner(
                BannerTone::Warn,
                format!(
                    "Root privileges required to accept drift — re-run with sudo, or run: {hint}"
                ),
            );
        } else {
            self.set_banner(
                BannerTone::Warn,
                format!("Plan preview is read-only — apply first or run: {hint}"),
            );
        }
    }

    fn action_restore_module(&mut self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        let mid = self.selected_module_id();
        if !self.can_restore_module() {
            let hint = self.format_restore_hint(mid);
            if self.mode.is_readonly() {
                self.set_banner(
                    BannerTone::Warn,
                    format!("Read-only mode — restore config with: {hint}"),
                );
            } else {
                self.set_banner(
                    BannerTone::Warn,
                    format!("Plan preview is read-only — apply first or run: {hint}"),
                );
            }
            return UserAction::None;
        }
        if !self.drifts_for_module(mid).is_empty() {
            return UserAction::RestoreModule(mid);
        }
        UserAction::None
    }

    fn action_repair_failed(&mut self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        if self.mode.is_readonly() {
            self.set_banner(
                BannerTone::Warn,
                format!(
                    "Read-only mode — retry failed modules with: sudo {} repair failed",
                    self.executable
                ),
            );
            return UserAction::None;
        }
        if !self.failed_modules.is_empty() {
            return UserAction::RepairFailed;
        }
        UserAction::None
    }

    fn action_open_editor(&mut self) -> UserAction {
        if self.is_running() {
            return UserAction::None;
        }
        if self.mode.is_readonly() {
            self.set_banner(
                BannerTone::Warn,
                format!(
                    "Read-only mode — edit configuration with: sudo {} setup",
                    self.executable
                ),
            );
            return UserAction::None;
        }
        UserAction::OpenEditor
    }

    fn trigger_key_action(&mut self, action: KeyAction) -> UserAction {
        match action {
            KeyAction::RunPlan => self.action_run_plan(),
            KeyAction::SaveAndApply => self.action_save_and_apply(),
            KeyAction::OpenEditor => self.action_open_editor(),
            KeyAction::FocusDrift => {
                self.focus_drift_diff();
                UserAction::None
            }
            KeyAction::KeepDrift => {
                self.acknowledge_selected_drift_session_only();
                UserAction::None
            }
            KeyAction::AcceptDrift => self.action_accept_drift(),
            KeyAction::AcceptModuleDrifts => self.action_accept_module_drifts(),
            KeyAction::PrevDrift => {
                self.step_drift_selection(false);
                UserAction::None
            }
            KeyAction::NextDrift => {
                self.step_drift_selection(true);
                UserAction::None
            }
            KeyAction::RestoreModule => self.action_restore_module(),
            KeyAction::RepairFailed => self.action_repair_failed(),
            KeyAction::Quit => self.action_quit(),
            KeyAction::CancelRun => self.action_cancel_run(),
            KeyAction::ToggleMouse => self.toggle_mouse_capture(),
            KeyAction::CycleFocus => {
                self.cycle_focus(true);
                UserAction::None
            }
            KeyAction::ToggleSelectedModule => {
                self.toggle_module_enabled_setup_only(self.selected_module_idx);
                UserAction::None
            }
            KeyAction::CycleAccounts => {
                if self.is_setup_editable() {
                    self.cycle_accounts_inline();
                }
                UserAction::None
            }
            KeyAction::ToggleQuickOption => {
                if self.is_setup_editable() {
                    let count = self.quick_options_for(self.selected_module_id()).len();
                    if count > 0 {
                        self.toggle_quick_option_setup_only(self.selected_option_idx % count);
                    }
                }
                UserAction::None
            }
            KeyAction::StartFilter => {
                self.start_filter_input();
                UserAction::None
            }
        }
    }

    fn handle_up(&mut self) {
        match self.focus {
            FocusPane::Modules => {
                self.follow_active_module = false;
                if self.selected_module_idx > 0 {
                    self.selected_module_idx -= 1;
                } else {
                    self.selected_module_idx = self.modules.len().saturating_sub(1);
                }
                self.selected_option_idx = 0;
                self.selected_drift_idx = 0;
                self.inspector_scroll = 0;
                self.drift_view_dismissed = false;
            }
            FocusPane::Inspector => {
                self.inspector_scroll = self.inspector_scroll.saturating_sub(1);
            }
            FocusPane::ActivityLog => {
                self.scroll_activity_up(1);
            }
        }
    }

    fn handle_down(&mut self) {
        match self.focus {
            FocusPane::Modules => {
                self.follow_active_module = false;
                if !self.modules.is_empty() {
                    self.selected_module_idx = (self.selected_module_idx + 1) % self.modules.len();
                }
                self.selected_option_idx = 0;
                self.selected_drift_idx = 0;
                self.inspector_scroll = 0;
                self.drift_view_dismissed = false;
            }
            FocusPane::Inspector => {
                let max_scroll = self.last_inspector_max_scroll.get();
                self.inspector_scroll = self.inspector_scroll.saturating_add(1).min(max_scroll);
            }
            FocusPane::ActivityLog => {
                self.scroll_activity_down(1);
            }
        }
    }

    fn scroll_activity_up(&mut self, lines: usize) {
        let total = self.filtered_activity_indices().len();
        let viewport = self.last_activity_viewport_h.get().max(1);
        let max_scroll = total.saturating_sub(viewport);
        let current = if self.activity_follow {
            max_scroll
        } else {
            self.activity_scroll.min(max_scroll)
        };
        self.activity_follow = false;
        self.activity_scroll = current.saturating_sub(lines);
    }

    fn scroll_activity_down(&mut self, lines: usize) {
        let total = self.filtered_activity_indices().len();
        let viewport = self.last_activity_viewport_h.get().max(1);
        let max_scroll = total.saturating_sub(viewport);
        if self.activity_follow {
            self.activity_scroll = max_scroll;
            return;
        }
        let next = self.activity_scroll.saturating_add(lines);
        if next >= max_scroll {
            self.activity_scroll = max_scroll;
            self.activity_follow = true;
        } else {
            self.activity_scroll = next;
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let mut panes = vec![FocusPane::Modules];
        if self.inspector_collapse.is_expanded() {
            panes.push(FocusPane::Inspector);
        }
        if self.activity_collapse.is_expanded() {
            panes.push(FocusPane::ActivityLog);
        }
        let pos = panes.iter().position(|p| *p == self.focus).unwrap_or(0);
        let next = if forward {
            (pos + 1) % panes.len()
        } else {
            (pos + panes.len() - 1) % panes.len()
        };
        self.focus = panes[next];
    }

    fn focus_drift_diff(&mut self) {
        if self.drifts.is_empty() {
            self.set_banner(BannerTone::Info, "No configuration drift detected.");
            return;
        }
        let current_mod = self.selected_module_id();
        let target_mod = if self
            .drifts
            .iter()
            .any(|d| d.module == current_mod && d.resolution == DriftResolution::Unresolved)
        {
            current_mod
        } else if let Some(first_unacked) = self
            .drifts
            .iter()
            .find(|d| d.resolution == DriftResolution::Unresolved)
        {
            first_unacked.module
        } else {
            self.drifts[0].module
        };
        let first_unresolved_idx = self
            .drifts
            .iter()
            .filter(|d| d.module == target_mod)
            .position(|d| d.resolution == DriftResolution::Unresolved)
            .unwrap_or(0);
        if let Some(idx) = self.modules.iter().position(|m| m.id == target_mod) {
            if self.selected_module_idx != idx {
                self.selected_module_idx = idx;
                self.selected_drift_idx = first_unresolved_idx;
            } else if self
                .selected_drift_for_current_module()
                .is_some_and(|d| d.resolution != DriftResolution::Unresolved)
            {
                self.selected_drift_idx = first_unresolved_idx;
            }
        }
        if !self.inspector_collapse.is_expanded() {
            self.inspector_collapse = CollapseState::PinnedExpanded;
        }
        self.drift_view_active = true;
        self.drift_view_dismissed = false;
        self.inspector_scroll = 0;
        self.focus = FocusPane::Inspector;
    }

    fn acknowledge_selected_drift_session_only(&mut self) -> bool {
        let mid = self.selected_module_id();
        let target_key = self
            .selected_drift_for_current_module()
            .filter(|d| d.resolution == DriftResolution::Unresolved)
            .map(|d| d.key.clone());
        let Some(target_key) = target_key else {
            return false;
        };
        let mut acknowledged_resource = None;
        for drift in &mut self.drifts {
            if drift.module == mid
                && drift.key == target_key
                && drift.resolution == DriftResolution::Unresolved
            {
                drift.resolution = DriftResolution::KeptSession;
                acknowledged_resource = Some(drift.resource.clone());
                break;
            }
        }
        if let Some(resource) = acknowledged_resource {
            self.set_banner(
                BannerTone::Info,
                format!(
                    "Kept local drift on {resource} for this session only (baselines on disk unchanged)."
                ),
            );
            true
        } else {
            false
        }
    }
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.right()
        && row >= rect.y
        && row < rect.bottom()
}

fn on_off(val: bool) -> &'static str {
    if val {
        "on"
    } else {
        "off"
    }
}

fn classify_baseline_status(reason: &str) -> String {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("local change") || lower.contains("edited") || lower.contains("outside") {
        "edited outside vm-init · baseline hash preserved".to_string()
    } else if lower.contains("baseline") {
        format!("baseline hash: {reason}")
    } else {
        "baseline hash differs · local change preserved".to_string()
    }
}
