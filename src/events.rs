use serde::{Deserialize, Serialize};

use crate::config::ModuleId;
use crate::reconcile::DriftDetails;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Ok,
    Skip,
    Warn,
    Fail,
    Step,
    Installed,
    Upgraded,
    Current,
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteKind {
    Info,
    Session,
    Action,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub phase: Option<String>,
    pub label: String,
    pub percent: Option<u8>,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    pub bytes_per_sec: Option<u64>,
    pub eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    ModuleStarted {
        module: ModuleId,
        index: usize,
        total: usize,
    },
    ModuleFinished {
        module: ModuleId,
        outcome: String,
        detail: String,
        elapsed_ms: u64,
    },
    Step {
        module: Option<ModuleId>,
        message: String,
    },
    Progress {
        module: Option<ModuleId>,
        update: ProgressUpdate,
    },
    LogLine {
        module: Option<ModuleId>,
        level: LogLevel,
        message: String,
    },
    Note {
        module: Option<ModuleId>,
        kind: NoteKind,
        summary: String,
        message: String,
    },
    ReconcileDiff {
        module: ModuleId,
        key: String,
        resource: String,
        expected: String,
        observed: String,
        reason: String,
        acceptable: bool,
        details: DriftDetails,
    },
    FirewallCountdown {
        seconds_remaining: u64,
        total_seconds: u64,
    },
    PhaseChanged {
        phase: String,
    },
    Finished {
        exit_code: i32,
        summary: String,
    },
}
