use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::ModuleId;
use crate::reconcile::{DriftDetails, Reconciler, ResourceState};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportRow {
    pub module: ModuleId,
    pub resource: String,
    pub label: Option<String>,
    pub state: ResourceState,
    pub expected: String,
    pub observed: String,
    pub reason: String,
    pub changed: bool,
    #[serde(default)]
    pub details: DriftDetails,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Difference {
    pub resource: String,
    pub expected: String,
    pub observed: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<DriftDetails>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleConfigSummary {
    pub configuration_state: String,
    pub changed: bool,
    pub differences: Vec<Difference>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleStatus {
    Ok,
    Warned,
    NeedsAction,
    Failed,
    Skipped,
    NotRun,
    PendingRemoval,
    Removed,
}

impl ModuleStatus {
    pub fn desired_state(self) -> &'static str {
        match self {
            ModuleStatus::Skipped => "not_managed",
            ModuleStatus::PendingRemoval | ModuleStatus::Removed => "absent",
            _ => "managed",
        }
    }

    pub fn observed_state(self) -> &'static str {
        match self {
            ModuleStatus::Ok => "healthy",
            ModuleStatus::Warned => "warnings",
            ModuleStatus::NeedsAction => "needs_action",
            ModuleStatus::Failed => "drifted",
            ModuleStatus::PendingRemoval => "present",
            ModuleStatus::Removed => "absent",
            ModuleStatus::Skipped | ModuleStatus::NotRun => "not_checked",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModuleReportInput {
    pub module: ModuleId,
    pub status: ModuleStatus,
    pub detail: String,
    pub elapsed_seconds: f64,
    pub last_outcome: String,
    pub desired_state_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusMessage {
    pub kind: String,
    pub module: String,
    pub summary: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleStatusJson {
    pub name: String,
    pub status: ModuleStatus,
    pub detail: String,
    pub elapsed_seconds: f64,
    pub last_outcome: String,
    pub desired_state: String,
    pub observed_state: String,
    #[serde(flatten)]
    pub configuration: ModuleConfigSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusJson {
    pub schema_version: u32,
    pub version: String,
    pub run_id: String,
    pub config: String,
    pub config_sha256: String,
    pub modules: Vec<ModuleStatusJson>,
    pub messages: Vec<StatusMessage>,
}

pub fn module_summary(rows: &[ReportRow], module: ModuleId) -> ModuleConfigSummary {
    let mut latest_by_resource: BTreeMap<&str, &ReportRow> = BTreeMap::new();
    let mut changed = false;

    for row in rows {
        if row.module != module {
            continue;
        }
        if row.changed {
            changed = true;
        }
        latest_by_resource.insert(&row.resource, row);
    }

    if latest_by_resource.is_empty() {
        return ModuleConfigSummary {
            configuration_state: "not_checked".to_string(),
            changed: false,
            differences: Vec::new(),
        };
    }

    let mut has_unknown = false;
    let mut has_drifted = false;
    let mut has_pending = false;
    let mut differences = Vec::new();

    for row in latest_by_resource.values() {
        match row.state {
            ResourceState::Unknown => has_unknown = true,
            ResourceState::Drifted => has_drifted = true,
            ResourceState::Pending => has_pending = true,
            ResourceState::InSync | ResourceState::NotChecked => {}
        }
        if row.state != ResourceState::InSync {
            differences.push(Difference {
                resource: row.label.clone().unwrap_or_else(|| row.resource.clone()),
                expected: row.expected.clone(),
                observed: row.observed.clone(),
                reason: row.reason.clone(),
                key: Some(row.resource.clone()),
                details: if row.details.is_empty() {
                    None
                } else {
                    Some(row.details.clone())
                },
            });
        }
    }

    let configuration_state = if has_unknown {
        "unknown"
    } else if has_drifted {
        "drifted"
    } else if has_pending {
        "pending"
    } else {
        "in_sync"
    };

    ModuleConfigSummary {
        configuration_state: configuration_state.to_string(),
        changed,
        differences,
    }
}

pub fn build_status_json(
    version: &str,
    run_id: &str,
    config: &str,
    config_sha256: &str,
    modules: &[ModuleReportInput],
    messages: &[StatusMessage],
    reconciler: &Reconciler,
) -> StatusJson {
    let module_rows = modules
        .iter()
        .map(|entry| ModuleStatusJson {
            name: entry.module.as_str().to_string(),
            status: entry.status,
            detail: entry.detail.clone(),
            elapsed_seconds: entry.elapsed_seconds,
            last_outcome: entry.last_outcome.clone(),
            desired_state: entry
                .desired_state_override
                .clone()
                .unwrap_or_else(|| entry.status.desired_state().to_string()),
            observed_state: entry.status.observed_state().to_string(),
            configuration: reconciler.module_summary(entry.module),
        })
        .collect();

    StatusJson {
        schema_version: 1,
        version: version.to_string(),
        run_id: run_id.to_string(),
        config: config.to_string(),
        config_sha256: config_sha256.to_string(),
        modules: module_rows,
        messages: messages.to_vec(),
    }
}

pub fn has_failure_for_mode(status: &StatusJson, include_pending_removal: bool) -> bool {
    status.modules.iter().any(|m| {
        matches!(m.status, ModuleStatus::Failed | ModuleStatus::NotRun)
            || (include_pending_removal && m.status == ModuleStatus::PendingRemoval)
    })
}

pub fn has_failure(status: &StatusJson) -> bool {
    has_failure_for_mode(status, false)
}
