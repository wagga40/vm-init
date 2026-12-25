use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::config::ModuleId;
use crate::layout::write_atomic_file;
use crate::reconcile::{backup_entry, backup_path, ReconcileAction, ReconcileError, Reconciler};

#[derive(Debug, Clone, Copy)]
pub struct FileReconcileRequest<'a> {
    pub module: ModuleId,
    pub key: &'a str,
    pub label: Option<&'a str>,
    pub source: &'a Path,
    pub destination: &'a Path,
    pub mode: u32,
    pub legacy: bool,
}

pub fn file_value(path: &Path) -> Result<String, ReconcileError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok("absent".to_string()),
        Err(source) => {
            return Err(ReconcileError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).map_err(|source| ReconcileError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        return Ok(format!("symlink:{}", target.to_string_lossy()));
    }
    if meta.file_type().is_file() {
        let mut file = File::open(path).map_err(|source| ReconcileError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = file.read(&mut buf).map_err(|source| ReconcileError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        return Ok(hex::encode(hasher.finalize()));
    }
    Ok("not-a-file".to_string())
}

/// Reconcile a root-owned system file. Account-owned files must never be passed here.
pub fn reconcile_system_file(
    reconciler: &mut Reconciler,
    req: &FileReconcileRequest<'_>,
) -> Result<ReconcileAction, ReconcileError> {
    reconcile_system_file_with_hook(reconciler, req, || Ok(()))
}

/// Same as `reconcile_system_file`, invoking `before_write` right before the TOCTOU check.
pub fn reconcile_system_file_with_hook<F>(
    reconciler: &mut Reconciler,
    req: &FileReconcileRequest<'_>,
    before_write: F,
) -> Result<ReconcileAction, ReconcileError>
where
    F: FnOnce() -> Result<(), ReconcileError>,
{
    let desired = file_value(req.source)?;
    let observed = file_value(req.destination)?;
    let action = reconciler.decide(
        req.module, req.key, req.label, &desired, &observed, req.legacy,
    )?;

    match action {
        ReconcileAction::Drift => {
            return Err(ReconcileError::Drift {
                resource: req.label.unwrap_or(req.key).to_string(),
                expected: desired,
                observed,
            });
        }
        ReconcileAction::Unchanged => {
            reconciler.accept(req.module, req.key, req.label, &desired, &observed, false)?;
            return Ok(ReconcileAction::Unchanged);
        }
        ReconcileAction::Unknown => return Ok(ReconcileAction::Unknown),
        ReconcileAction::Apply => {}
    }

    if reconciler.options().is_readonly() {
        return Ok(ReconcileAction::Apply);
    }

    reconciler.begin(req.key, &desired, &observed)?;
    if let Some(parent) = req.destination.parent() {
        fs::create_dir_all(parent).map_err(|source| ReconcileError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    before_write()?;

    if file_value(req.destination)? != observed {
        return Err(ReconcileError::Toctou(req.destination.to_path_buf()));
    }

    let backup = backup_path(
        reconciler.state_dir(),
        req.key,
        &reconciler.options().run_id,
    );
    backup_entry(req.destination, &backup)?;

    let bytes = fs::read(req.source).map_err(|source| ReconcileError::Io {
        path: req.source.to_path_buf(),
        source,
    })?;
    write_atomic_file(req.destination, &bytes, req.mode).map_err(|source| ReconcileError::Io {
        path: req.destination.to_path_buf(),
        source,
    })?;

    if file_value(req.destination)? != desired {
        return Err(ReconcileError::VerificationFailed(format!(
            "destination {} did not match desired digest",
            req.destination.display()
        )));
    }

    reconciler.accept(req.module, req.key, req.label, &desired, &desired, true)?;
    Ok(ReconcileAction::Apply)
}
