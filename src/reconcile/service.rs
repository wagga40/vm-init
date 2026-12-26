use crate::config::ModuleId;
use crate::reconcile::diff::{DriftDetails, DriftField};
use crate::reconcile::{CmdExec, ReconcileAction, ReconcileError, Reconciler, ResourceState};

fn service_drift_details(service: &str, actual: &str) -> DriftDetails {
    let mut details = DriftDetails::default();
    if actual != "enabled" {
        details.fields.push(DriftField {
            name: format!("systemd unit {service}"),
            expected: "enabled".to_string(),
            observed: actual.to_string(),
        });
    }
    details
}

pub fn inspect_service(
    reconciler: &mut Reconciler,
    cmd: &dyn CmdExec,
    module: ModuleId,
    service: &str,
    legacy: bool,
) -> Result<ReconcileAction, ReconcileError> {
    let output = cmd.run_capture("systemctl", &["is-enabled", service])?;
    let actual = {
        let trimmed = output.stdout.trim();
        if trimmed.is_empty() {
            "absent".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let key = format!("{}.service.{service}", module.as_str());
    let details = service_drift_details(service, &actual);
    let action =
        reconciler.decide_with_details(module, &key, None, "enabled", &actual, legacy, details)?;
    if action == ReconcileAction::AcceptedDrift {
        return Ok(action);
    }
    let active = cmd.run_status("systemctl", &["is-active", "--quiet", service])? == 0;
    if !active {
        reconciler.report(
            module,
            &format!("{key}.runtime"),
            None,
            ResourceState::Pending,
            "active",
            "stopped",
            "service needs starting",
            false,
        );
    }
    Ok(action)
}

pub fn reconcile_service(
    reconciler: &mut Reconciler,
    cmd: &dyn CmdExec,
    module: ModuleId,
    service: &str,
    legacy: bool,
) -> Result<ReconcileAction, ReconcileError> {
    let actual = query_is_enabled_strict(cmd, service)?;
    let key = format!("{}.service.{service}", module.as_str());
    let details = service_drift_details(service, &actual);
    let action =
        reconciler.decide_with_details(module, &key, None, "enabled", &actual, legacy, details)?;

    if action == ReconcileAction::Drift {
        return Err(ReconcileError::Drift {
            resource: key,
            expected: "enabled".to_string(),
            observed: actual,
        });
    }
    if action == ReconcileAction::AcceptedDrift {
        return Ok(action);
    }

    if action == ReconcileAction::Apply {
        if !reconciler.options().is_readonly() {
            reconciler.begin(&key, "enabled", &actual)?;
            if actual == "masked" {
                ensure_status_ok(cmd, "systemctl", &["unmask", service])?;
                let unmasked = query_is_enabled_strict(cmd, service)?;
                reconciler.checkpoint(&key, &unmasked)?;
            }
            ensure_status_ok(cmd, "systemctl", &["enable", service])?;
            ensure_status_ok(cmd, "systemctl", &["is-enabled", "--quiet", service])?;
            reconciler.accept(module, &key, None, "enabled", "enabled", true)?;
        }
    } else if action == ReconcileAction::Unchanged {
        reconciler.accept(module, &key, None, "enabled", "enabled", false)?;
    }

    let active = cmd.run_status("systemctl", &["is-active", "--quiet", service])? == 0;
    if !active {
        if reconciler.options().is_readonly() {
            reconciler.report(
                module,
                &format!("{key}.runtime"),
                None,
                ResourceState::Pending,
                "active",
                "stopped",
                "service needs starting",
                false,
            );
            if reconciler.options().verify {
                return Err(ReconcileError::VerificationFailed(format!(
                    "service '{service}' is not active"
                )));
            }
        } else {
            ensure_status_ok(cmd, "systemctl", &["start", service])?;
            ensure_status_ok(cmd, "systemctl", &["is-active", "--quiet", service])?;
            reconciler.report(
                module,
                &format!("{key}.runtime"),
                None,
                ResourceState::InSync,
                "active",
                "active",
                "service started",
                true,
            );
        }
    }

    Ok(action)
}

fn query_is_enabled_strict(cmd: &dyn CmdExec, service: &str) -> Result<String, ReconcileError> {
    let output = cmd.run_capture("systemctl", &["is-enabled", service])?;
    let trimmed = output.stdout.trim();
    if trimmed.is_empty() && !output.success() {
        return Err(ReconcileError::CommandFailed {
            command: format!("systemctl is-enabled {service}"),
            message: output.stderr.trim().to_string(),
        });
    }
    Ok(trimmed.to_string())
}

fn ensure_status_ok(cmd: &dyn CmdExec, program: &str, args: &[&str]) -> Result<(), ReconcileError> {
    let status = cmd.run_status(program, args)?;
    if status != 0 {
        return Err(ReconcileError::CommandFailed {
            command: format!("{program} {}", args.join(" ")),
            message: format!("exited with status {status}"),
        });
    }
    Ok(())
}
